//! `pluto providers` — add and inspect configured providers.
//!
//! The steps of adding a provider are here rather than in the command or the
//! overlay, because both drive them: `pluto providers add` runs them from a
//! shell and `/provider add` runs them from the TUI. Splitting the sequence
//! across the two surfaces is how they would come to disagree about where the
//! key goes.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use pluto_engine::config::EngineConfig;
use pluto_engine::credentials::{self, Credentials, SecretString};
use pluto_engine::models::{CredentialCheck, ModelSource, OpenRouterSource, apply_sync};

use crate::config::{
    ensure_config_file,
    provider_section::{ProviderSection, append, validate_name},
};
use crate::paths::{config_path, credentials_path, models_path};

/// A provider the setup flow can offer, with everything already known about
/// it.
///
/// The built-ins are listed rather than derived from `ProviderKind` because
/// this table carries presentation the engine has no business holding — a
/// description, and whether the endpoint needs a key at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderChoice {
    pub name: &'static str,
    pub description: &'static str,
    pub base_url: &'static str,
    /// Whether this endpoint authenticates. A local server does not, and
    /// asking for a key it will ignore is a confusing first question.
    pub needs_key: bool,
    /// Whether a catalog can be synced from it. Only OpenRouter today; the
    /// others are configured but their models still come from `[models.*]`.
    pub syncable: bool,
}

pub const BUILT_IN_PROVIDERS: [ProviderChoice; 3] = [
    ProviderChoice {
        name: "openrouter",
        description: "Hundreds of models behind one key",
        base_url: "https://openrouter.ai/api/v1",
        needs_key: true,
        syncable: true,
    },
    ProviderChoice {
        name: "opencode",
        description: "OpenCode Zen",
        base_url: "https://opencode.ai/zen/v1",
        needs_key: true,
        syncable: false,
    },
    ProviderChoice {
        name: "lmstudio",
        description: "A local LM Studio server",
        base_url: "http://localhost:1234/v1",
        needs_key: false,
        syncable: false,
    },
];

pub fn built_in(name: &str) -> Option<ProviderChoice> {
    BUILT_IN_PROVIDERS
        .into_iter()
        .find(|choice| choice.name == name)
}

/// Everything the flow needs to add one provider.
#[derive(Debug, Clone)]
pub struct ProviderSetup {
    pub name: String,
    pub base_url: String,
    /// `None` for an endpoint that does not authenticate.
    pub api_key: Option<SecretString>,
    /// Only for a custom provider; built-ins know their own variable.
    pub api_key_env: Option<String>,
}

impl ProviderSetup {
    /// Build the setup for a provider the overlay offered.
    ///
    /// The overlay only ever offers built-ins — a custom endpoint needs a base
    /// URL and a variable name, which is a form, not a picker, and belongs on
    /// `pluto providers add --base-url`. An unknown name here still produces a
    /// `ProviderSetup`; `add` rejects it with the reason.
    pub fn for_name(name: &str, api_key: Option<SecretString>) -> Self {
        let choice = built_in(name);
        Self {
            name: name.to_string(),
            base_url: choice
                .map(|choice| choice.base_url.to_string())
                .unwrap_or_default(),
            api_key,
            api_key_env: None,
        }
    }
}

/// What adding a provider actually did, so each surface can report it in its
/// own voice rather than this module printing into one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOutcome {
    pub name: String,
    pub credential: CredentialCheck,
    /// `None` when the provider has no catalog to sync.
    pub synced_models: Option<usize>,
}

/// Add a provider: check the key, store it, write the section, sync a catalog.
///
/// Ordered so provider credentials and endpoint data are not written until the
/// credential has been checked. The harmless default config skeleton may be
/// created first so a clean install can start and reach this flow.
pub async fn add(setup: ProviderSetup) -> Result<SetupOutcome> {
    validate_name(&setup.name)?;
    if built_in(&setup.name).is_none() && setup.api_key_env.is_none() {
        bail!("a custom provider needs the name of the environment variable holding its key");
    }
    // Checked before the network call and before anything is stored. `append`
    // would refuse at the end anyway, but by then the credential has been
    // overwritten and the user has waited on a request whose answer could not
    // have changed the outcome.
    let config_path = config_path()?;
    ensure_config_file(&config_path)?;
    ensure_not_configured(&setup.name)?;

    let client = reqwest::Client::new();
    let source = OpenRouterSource::new(
        client,
        setup.name.clone(),
        setup.base_url.clone(),
        setup.api_key.as_ref().map(|key| key.expose().to_string()),
    );
    let syncable = built_in(&setup.name).is_none_or(|choice| choice.syncable);

    let credential = tokio::time::timeout(SETUP_TIMEOUT, source.verify_credential())
        .await
        .map_err(|_| anyhow::anyhow!("{} did not answer within {SETUP_TIMEOUT:?}", setup.name))?
        .with_context(|| format!("checking the {} credential", setup.name))?;
    if credential == CredentialCheck::Rejected {
        bail!(
            "{} rejected that key. Check it was copied whole and has not been revoked.",
            setup.name
        );
    }

    // The key first: a config section naming a provider whose credential was
    // never stored is the more confusing of the two halves to be left with.
    if let Some(key) = &setup.api_key {
        let path = credentials_path()?;
        let mut credentials = credentials::load(&path);
        credentials.set(&setup.name, key.expose());
        credentials::store(&path, &credentials)
            .with_context(|| format!("storing the {} credential", setup.name))?;
    }

    append(
        config_path,
        &ProviderSection {
            name: setup.name.clone(),
            base_url: Some(setup.base_url.clone()),
            api_key_env: setup.api_key_env.clone(),
        },
    )?;

    let synced_models = if syncable {
        Some(sync_new_provider(&source).await?)
    } else {
        None
    };

    Ok(SetupOutcome {
        name: setup.name,
        credential,
        synced_models,
    })
}

/// Refuse early if the config already has this provider.
///
/// A missing or unparseable config is not "already configured" — `append`
/// creates one, and a config too broken to parse is a different error the
/// user will meet at launch with a better message than this one could give.
fn ensure_not_configured(name: &str) -> Result<()> {
    let path = config_path()?;
    let Ok(config) = EngineConfig::load(&path) else {
        return Ok(());
    };
    if config.providers.has_endpoint(name) {
        bail!(
            "`{name}` is already configured; edit {} to change it",
            path.display()
        );
    }
    Ok(())
}

/// Fetch and merge the new provider's catalog into `models.toml`.
async fn sync_new_provider(source: &OpenRouterSource) -> Result<usize> {
    let path = models_path()?;
    let mut cache = pluto_engine::models::load(&path);
    let fetched = tokio::time::timeout(SETUP_TIMEOUT, source.fetch())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "{} did not send its catalog within {SETUP_TIMEOUT:?}",
                source.provider()
            )
        })?
        .with_context(|| format!("syncing the {} catalog", source.provider()))?;
    let summary = apply_sync(&mut cache, source.provider(), fetched);
    pluto_engine::models::store(&path, &cache)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(summary.total())
}

pub async fn run(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("add") => add_command(&args[1..]).await,
        Some("list") => list_command(),
        Some(other) => Err(anyhow::anyhow!(
            "unknown providers subcommand {other:?}; expected `add` or `list`"
        )),
        None => Err(anyhow::anyhow!(
            "usage: pluto providers <add|list>\n  \
             add <name> [--base-url <url>] [--api-key-env <VAR>]"
        )),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pluto: {error:#}");
            1
        }
    }
}

async fn add_command(args: &[String]) -> Result<()> {
    let Some(name) = args.first() else {
        bail!("usage: pluto providers add <name> [--base-url <url>] [--api-key-env <VAR>]");
    };
    let mut base_url = None;
    let mut api_key_env = None;
    let mut rest = &args[1..];
    while let [flag, value, tail @ ..] = rest {
        match flag.as_str() {
            "--base-url" => base_url = Some(value.clone()),
            "--api-key-env" => api_key_env = Some(value.clone()),
            other => bail!("unknown flag {other:?}"),
        }
        rest = tail;
    }
    if !rest.is_empty() {
        bail!("flag {:?} is missing its value", rest[0]);
    }

    let choice = built_in(name);
    let base_url = base_url
        .or_else(|| choice.map(|choice| choice.base_url.to_string()))
        .with_context(|| format!("{name:?} is not a built-in provider; pass --base-url"))?;
    let needs_key = choice.is_none_or(|choice| choice.needs_key);
    // Before the prompt, not only inside `add`: asking someone to paste a
    // secret and then telling them it was never wanted is a bad trade for one
    // duplicated cheap check.
    validate_name(name)?;
    ensure_not_configured(name)?;

    // Read from the terminal rather than from a flag or an argument: a key on
    // the command line lands in the shell history file, which is the same
    // class of leak as a key in `config.toml`.
    let api_key = if needs_key {
        Some(SecretString::from(prompt_for_key(name)?))
    } else {
        None
    };

    let outcome = add(ProviderSetup {
        name: name.clone(),
        base_url,
        api_key,
        api_key_env,
    })
    .await?;

    report(&outcome);
    Ok(())
}

/// Read a key from the terminal with echo disabled.
///
/// Falls back to a visible read when stdin is not a terminal — a piped key is
/// a deliberate choice by whoever piped it, and failing there would break
/// scripted setup for no gain.
fn prompt_for_key(provider: &str) -> Result<String> {
    use std::io::Write;

    // Prompt on stderr, not stdout: `pluto providers add` may have its stdout
    // redirected, and a prompt that scrolls into a log while the terminal sits
    // blank looks like a hang.
    eprint!("{provider} API key (input hidden): ");
    std::io::stderr().flush().ok();
    let key = read_hidden_line()?;
    eprintln!();
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("no key entered");
    }
    Ok(key)
}

/// Read a line without echoing it, through `crossterm`'s raw mode.
///
/// Raw mode rather than a `termios` guard of our own: crossterm is already a
/// dependency and already the thing this project uses to own the terminal, so
/// there is no new dependency and no second, Unix-only implementation of a
/// facility the TUI has.
///
/// Raw mode also means no line discipline, so Backspace and Enter are handled
/// here. Ctrl+C must be too — in raw mode it arrives as a keystroke rather
/// than a signal, and without this arm it would be typed into the key.
fn read_hidden_line() -> Result<String> {
    use crossterm::event::read;
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        // A piped key is a deliberate choice by whoever piped it; failing here
        // would break scripted setup for no gain, and there is no echo to
        // suppress.
        use std::io::BufRead;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line);
    }

    enable_raw_mode()?;
    let outcome = read_key_events(|| read().map_err(anyhow::Error::from));
    // Restored before the result is inspected: returning early on an error
    // would leave the user's terminal in raw mode.
    disable_raw_mode()?;
    outcome
}

/// The keystroke loop, over an injected source so it is testable without a
/// terminal.
fn read_key_events(mut next: impl FnMut() -> Result<crossterm::event::Event>) -> Result<String> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

    let mut key = String::new();
    loop {
        let Event::Key(event) = next()? else {
            continue;
        };
        // Windows reports press *and* release; without this every character
        // would be entered twice.
        if event.kind != KeyEventKind::Press {
            continue;
        }
        match event.code {
            KeyCode::Enter => return Ok(key),
            KeyCode::Backspace => {
                key.pop();
            }
            KeyCode::Esc => bail!("cancelled"),
            KeyCode::Char('c' | 'd') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                bail!("cancelled")
            }
            KeyCode::Char(character) => key.push(character),
            _ => {}
        }
    }
}

fn report(outcome: &SetupOutcome) {
    match outcome.credential {
        CredentialCheck::Valid => println!("{}: key accepted", outcome.name),
        CredentialCheck::Unsupported => println!(
            "{}: key stored (this endpoint offers no way to check it)",
            outcome.name
        ),
        // `add` refuses before reaching here, but keep reporting total rather
        // than turning a future caller's rejected outcome into a process
        // panic.
        CredentialCheck::Rejected => println!("{}: key rejected", outcome.name),
    }
    match outcome.synced_models {
        Some(count) => println!("{}: synced {count} models", outcome.name),
        None => println!(
            "{}: no catalog to sync; add its models under [models.*]",
            outcome.name
        ),
    }
    println!("added to ~/.pluto/config.toml — restart pluto to use it");
}

fn list_command() -> Result<()> {
    let path = config_path()?;
    ensure_config_file(&path)?;
    let config =
        EngineConfig::load(&path).with_context(|| format!("loading {}", path.display()))?;
    let stored = credentials::load(credentials_path()?);
    let cache = pluto_engine::models::load(models_path()?);

    let mut any = false;
    for choice in BUILT_IN_PROVIDERS {
        if !config.providers.has_endpoint(choice.name) {
            continue;
        }
        println!("{}", describe(choice.name, &stored, &cache));
        any = true;
    }
    // Everything else the config declares, in name order. Listing the
    // built-ins first keeps the familiar ones at the top; nothing declared is
    // omitted, whether or not this binary has a built-in entry for it.
    for name in config
        .providers
        .names()
        .filter(|name| !BUILT_IN_PROVIDERS.iter().any(|choice| choice.name == *name))
    {
        println!("{}", describe(name, &stored, &cache));
        any = true;
    }
    if !any {
        println!("no providers configured; run `pluto providers add openrouter`");
    }
    Ok(())
}

/// One provider line: where its key comes from and how many models it serves.
///
/// The key itself is never printed, only its source — which is the part a
/// person debugging "why is it asking for a credential" actually needs.
fn describe(name: &str, stored: &Credentials, cache: &pluto_engine::models::ModelsFile) -> String {
    let credential = if stored.providers().any(|provider| provider == name) {
        "credentials.toml"
    } else {
        "environment"
    };
    let models = cache
        .providers
        .get(name)
        .map_or(0, std::collections::BTreeMap::len);
    format!("{name:<16} key: {credential:<17} {models} synced models")
}

/// How long the setup flow waits on a provider before giving up.
///
/// Bounded because this runs while a person watches a prompt: an endpoint that
/// hangs must produce an error they can act on, not a terminal that never
/// comes back.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_providers_are_addressable_by_name() {
        assert_eq!(
            built_in("openrouter").map(|choice| choice.syncable),
            Some(true)
        );
        assert_eq!(
            built_in("lmstudio").map(|choice| choice.needs_key),
            Some(false)
        );
        assert!(built_in("nope").is_none());
    }

    /// A local server authenticates with anything, so asking for a key it
    /// ignores is a confusing first question.
    #[test]
    fn only_authenticating_endpoints_need_a_key() {
        let asking = BUILT_IN_PROVIDERS
            .into_iter()
            .filter(|choice| choice.needs_key)
            .map(|choice| choice.name)
            .collect::<Vec<_>>();

        assert_eq!(asking, vec!["openrouter", "opencode"]);
    }

    mod key_entry {
        use super::*;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

        fn press(code: KeyCode) -> Event {
            Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
        }

        fn typed(events: Vec<Event>) -> Result<String> {
            let mut remaining = events.into_iter();
            read_key_events(move || {
                remaining
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("ran out of events"))
            })
        }

        #[test]
        fn enter_finishes_the_key() {
            let key = typed(vec![
                press(KeyCode::Char('s')),
                press(KeyCode::Char('k')),
                press(KeyCode::Enter),
            ])
            .expect("read");

            assert_eq!(key, "sk");
        }

        /// Raw mode has no line discipline, so Backspace is only a correction
        /// if this loop makes it one.
        #[test]
        fn backspace_corrects_a_mistyped_character() {
            let key = typed(vec![
                press(KeyCode::Char('s')),
                press(KeyCode::Char('x')),
                press(KeyCode::Backspace),
                press(KeyCode::Char('k')),
                press(KeyCode::Enter),
            ])
            .expect("read");

            assert_eq!(key, "sk");
        }

        #[test]
        fn backspace_on_an_empty_key_is_harmless() {
            let key = typed(vec![press(KeyCode::Backspace), press(KeyCode::Enter)]).expect("read");

            assert!(key.is_empty());
        }

        /// In raw mode Ctrl+C arrives as a keystroke, not a signal. Without an
        /// arm for it, "abort this" would be typed into the credential.
        #[test]
        fn ctrl_c_cancels_rather_than_entering_a_character() {
            let cancelled = typed(vec![
                press(KeyCode::Char('s')),
                Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ]);

            assert!(cancelled.is_err());
        }

        #[test]
        fn escape_cancels() {
            assert!(typed(vec![press(KeyCode::Esc)]).is_err());
        }

        /// Windows reports press and release for every key; counting both
        /// would double every character of the credential.
        #[test]
        fn a_release_event_is_not_a_second_character() {
            let mut release = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
            release.kind = KeyEventKind::Release;

            let key = typed(vec![
                press(KeyCode::Char('s')),
                Event::Key(release),
                press(KeyCode::Enter),
            ])
            .expect("read");

            assert_eq!(key, "s");
        }
    }

    #[test]
    fn a_listed_provider_reports_where_its_key_comes_from() {
        let mut stored = Credentials::default();
        stored.set("openrouter", "sk-or-v1-secret");
        let cache = pluto_engine::models::ModelsFile::default();

        let line = describe("openrouter", &stored, &cache);

        assert!(line.contains("credentials.toml"), "{line}");
        assert!(!line.contains("sk-or-v1-secret"), "{line}");
        assert!(describe("opencode", &stored, &cache).contains("environment"));
    }
}
