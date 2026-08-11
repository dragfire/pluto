use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};
use pluto_tui::theme::Theme;

const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
struct WatchArgs {
    source: ThemeSource,
    playback_args: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum ThemeSource {
    File(PathBuf),
    Downloads(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    modified: SystemTime,
    len: u64,
}

fn main() -> Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    let mut theme_file = current_theme_file(&args.source)?;
    Theme::load_file(&theme_file)
        .with_context(|| format!("failed to load theme file {}", theme_file.display()))?;
    build_pluto_cli()?;

    let binary = pluto_cli_binary()?;
    let mut child = Some(spawn_playback(&binary, &args.playback_args, &theme_file)?);
    let mut current_fingerprint = fingerprint(&theme_file)?;

    eprintln!("Watching {}.", source_label(&args.source));
    eprintln!("Apply a theme in Pluto Theme Studio to restart playback.");

    loop {
        std::thread::sleep(POLL_INTERVAL);
        if let Some(running) = child.as_mut()
            && running.try_wait()?.is_some()
        {
            child = None;
        }

        let next_file = match current_theme_file(&args.source) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("Theme source unavailable: {error:#}");
                continue;
            }
        };
        let next_fingerprint = match fingerprint(&next_file) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("Theme file unavailable: {error:#}");
                continue;
            }
        };
        if next_file == theme_file && next_fingerprint == current_fingerprint {
            continue;
        }
        theme_file = next_file;
        current_fingerprint = next_fingerprint;

        if let Err(error) = Theme::load_file(&theme_file)
            .with_context(|| format!("failed to load theme file {}", theme_file.display()))
        {
            eprintln!("Theme update rejected; playback unchanged: {error:#}");
            continue;
        }

        if let Some(mut running) = child.take() {
            if running.try_wait()?.is_none() {
                running.kill().context("failed to stop mock playback")?;
            }
            running.wait().context("failed to reap mock playback")?;
        }
        child = Some(spawn_playback(&binary, &args.playback_args, &theme_file)?);
        eprintln!("Applied {}; mock playback restarted.", theme_file.display());
    }
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<WatchArgs> {
    let args = args.into_iter().collect::<Vec<_>>();
    let mut source = None;
    let mut playback_args = Vec::new();
    let mut index = 0;
    let mut forwarding = false;

    while index < args.len() {
        let argument = &args[index];
        if forwarding {
            playback_args.push(argument.clone());
        } else if argument == "--" {
            forwarding = true;
        } else if argument == "--theme-file" {
            index += 1;
            let path = args
                .get(index)
                .context("--theme-file requires a JSON path")?;
            set_source(&mut source, ThemeSource::File(PathBuf::from(path)))?;
        } else if let Some(path) = argument.strip_prefix("--theme-file=") {
            if path.is_empty() {
                bail!("--theme-file requires a JSON path");
            }
            set_source(&mut source, ThemeSource::File(PathBuf::from(path)))?;
        } else if argument == "--theme-downloads" {
            index += 1;
            let path = args
                .get(index)
                .context("--theme-downloads requires a directory path")?;
            set_source(&mut source, ThemeSource::Downloads(PathBuf::from(path)))?;
        } else if let Some(path) = argument.strip_prefix("--theme-downloads=") {
            if path.is_empty() {
                bail!("--theme-downloads requires a directory path");
            }
            set_source(&mut source, ThemeSource::Downloads(PathBuf::from(path)))?;
        } else {
            bail!("unknown watcher argument {argument:?}; put pluto-cli arguments after --");
        }
        index += 1;
    }

    let source = source.context(
        "usage: pluto-theme-watch (--theme-file PATH | --theme-downloads DIR) [-- PLUTO_CLI_PLAYBACK_ARGUMENTS...]",
    )?;
    if playback_args
        .iter()
        .any(|arg| arg == "--theme-file" || arg.starts_with("--theme-file="))
    {
        bail!("do not pass --theme-file after --; the watcher supplies it");
    }
    if playback_args.is_empty() {
        playback_args.push("--mock-playback-all".to_string());
    }
    Ok(WatchArgs {
        source,
        playback_args,
    })
}

fn set_source(target: &mut Option<ThemeSource>, source: ThemeSource) -> Result<()> {
    if target.replace(source).is_some() {
        bail!("specify exactly one of --theme-file or --theme-downloads");
    }
    Ok(())
}

fn build_pluto_cli() -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "-p", "pluto-cli", "--bin", "pluto-cli"])
        .status()
        .context("failed to invoke cargo build for pluto-cli")?;
    if !status.success() {
        bail!("cargo build for pluto-cli failed with {status}");
    }
    Ok(())
}

fn pluto_cli_binary() -> Result<PathBuf> {
    let mut path = std::env::current_exe().context("failed to locate watcher executable")?;
    path.set_file_name(if cfg!(windows) {
        "pluto-cli.exe"
    } else {
        "pluto-cli"
    });
    if !path.is_file() {
        bail!(
            "built pluto-cli executable was not found at {}",
            path.display()
        );
    }
    Ok(path)
}

fn spawn_playback(binary: &Path, playback_args: &[String], theme_file: &Path) -> Result<Child> {
    let mut command = Command::new(binary);
    command
        .args(playback_args)
        .arg("--theme-file")
        .arg(theme_file)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command.spawn().with_context(|| {
        format!(
            "failed to start mock playback with {}",
            theme_file.display()
        )
    })
}

fn current_theme_file(source: &ThemeSource) -> Result<PathBuf> {
    match source {
        ThemeSource::File(path) => Ok(path.clone()),
        ThemeSource::Downloads(directory) => newest_download(directory),
    }
}

fn newest_download(directory: &Path) -> Result<PathBuf> {
    let mut candidates = std::fs::read_dir(directory)
        .with_context(|| format!("failed to read downloads directory {}", directory.display()))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("pluto-runtime-theme-") || !name.ends_with(".json") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some((metadata.modified().ok()?, entry.path()))
        })
        .collect::<Vec<_>>();
    candidates.sort();
    candidates.pop().map(|(_, path)| path).with_context(|| {
        format!(
            "no pluto-runtime-theme-*.json file found in {}",
            directory.display()
        )
    })
}

fn source_label(source: &ThemeSource) -> String {
    match source {
        ThemeSource::File(path) => path.display().to_string(),
        ThemeSource::Downloads(path) => {
            format!("{} for the newest runtime theme download", path.display())
        }
    }
}

fn fingerprint(path: &Path) -> Result<Fingerprint> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("failed to inspect {}", path.display()))?;
    Ok(Fingerprint {
        modified: metadata
            .modified()
            .with_context(|| format!("failed to read modification time for {}", path.display()))?,
        len: metadata.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::{ThemeSource, WatchArgs, newest_download, parse_args};
    use std::fs;

    #[test]
    fn defaults_to_all_fixture_playback() {
        assert_eq!(
            parse_args(["--theme-file=theme.json".to_string()]).unwrap(),
            WatchArgs {
                source: ThemeSource::File("theme.json".into()),
                playback_args: vec!["--mock-playback-all".into()],
            }
        );
    }

    #[test]
    fn forwards_playback_arguments_after_separator() {
        assert_eq!(
            parse_args(
                [
                    "--theme-file",
                    "theme.json",
                    "--",
                    "--mock-playback",
                    "pluto-cli/fixtures/complex.jsonl",
                ]
                .map(str::to_string)
            )
            .unwrap(),
            WatchArgs {
                source: ThemeSource::File("theme.json".into()),
                playback_args: vec![
                    "--mock-playback".into(),
                    "pluto-cli/fixtures/complex.jsonl".into()
                ],
            }
        );
    }

    #[test]
    fn accepts_downloads_directory() {
        assert_eq!(
            parse_args(["--theme-downloads".into(), "/tmp/downloads".into()]).unwrap(),
            WatchArgs {
                source: ThemeSource::Downloads("/tmp/downloads".into()),
                playback_args: vec!["--mock-playback-all".into()],
            }
        );
    }

    #[test]
    fn selects_only_runtime_theme_downloads() {
        let directory =
            std::env::temp_dir().join(format!("pluto-theme-download-test-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("unrelated.json"), "{}").unwrap();
        let expected = directory.join("pluto-runtime-theme-test.json");
        fs::write(&expected, "{}").unwrap();

        assert_eq!(newest_download(&directory).unwrap(), expected);

        fs::remove_dir_all(directory).unwrap();
    }
}
