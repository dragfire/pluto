//! The environment of a stdio server.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use super::{StdioServer, ValueError};
use crate::credentials::SecretString;

/// What a server gets of the user's environment. Anything else can hold a
/// credential and has to be named in the entry. That includes other `LC_`
/// names: people use them to send values through `ssh`, which often accepts
/// all of them.
const INHERITED: [&str; 26] = [
    "HOME",
    "LANG",
    "LC_ADDRESS",
    "LC_ALL",
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NAME",
    "LC_NUMERIC",
    "LC_PAPER",
    "LC_TELEPHONE",
    "LC_TIME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TEMP",
    "TERM",
    "TMP",
    "TMPDIR",
    "USER",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

/// Whether every server gets this variable without naming it.
pub(super) fn is_inherited(name: &str) -> bool {
    INHERITED.contains(&name)
}

/// The variables of the user. It has no `Debug` output, because most of them
/// are none of Pluto's business.
pub(super) struct UserEnvironment(BTreeMap<OsString, OsString>);

impl UserEnvironment {
    pub fn of_this_process() -> Self {
        Self(std::env::vars_os().collect())
    }

    #[cfg(test)]
    pub fn from_pairs(variables: &[(&str, &str)]) -> Self {
        let pairs = variables.iter();
        Self(
            pairs
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }

    /// The value of a variable that an entry refers to.
    pub fn get(&self, name: &str) -> Option<OsString> {
        self.0.get(OsStr::new(name)).cloned()
    }

    fn inherited(&self) -> impl Iterator<Item = (&OsString, &OsString)> {
        self.0
            .iter()
            .filter(|(name, _)| name.to_str().is_some_and(is_inherited))
    }
}

/// The whole environment of one server. It holds secrets and has no `Debug`
/// output.
pub(super) struct ServerEnvironment {
    inherited: Vec<(OsString, OsString)>,
    /// From the entry. These win over an inherited variable of the same name.
    configured: Vec<(String, SecretString)>,
}

impl ServerEnvironment {
    pub fn resolve(server: &StdioServer, user: &UserEnvironment) -> Result<Self, ValueError> {
        let configured = server
            .env()
            .iter()
            .map(|(name, source)| Ok((name.clone(), source.resolve(|var| user.get(var))?)))
            .collect::<Result<_, ValueError>>()?;
        let inherited = user
            .inherited()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        Ok(Self {
            inherited,
            configured,
        })
    }

    pub fn configured_values(&self) -> impl Iterator<Item = &SecretString> {
        self.configured.iter().map(|(_, value)| value)
    }

    /// In the order in which they have to be set.
    pub fn variables(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        let inherited = self.inherited.iter();
        let configured = self.configured.iter();
        inherited
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .chain(configured.map(|(name, value)| (name.as_ref(), value.expose().as_ref())))
    }
}

#[cfg(test)]
mod tests {
    use super::super::McpTransport;
    use super::super::config::server_for_test;
    use super::*;

    fn environment(
        entry: &str,
        user: &[(&str, &str)],
    ) -> Result<Vec<(String, String)>, ValueError> {
        let config = server_for_test(entry);
        let McpTransport::Stdio(server) = config.transport() else {
            panic!("the test entry is a stdio server");
        };
        let resolved = ServerEnvironment::resolve(server, &UserEnvironment::from_pairs(user))?;
        let text = |text: &OsStr| text.to_str().unwrap().to_string();
        let set: BTreeMap<_, _> = resolved
            .variables()
            .map(|(name, value)| (text(name), text(value)))
            .collect();
        Ok(set.into_iter().collect())
    }

    #[test]
    fn a_server_inherits_exactly_these_variables() {
        let inherited = [
            "HOME",
            "LANG",
            "LC_ADDRESS",
            "LC_ALL",
            "LC_COLLATE",
            "LC_CTYPE",
            "LC_IDENTIFICATION",
            "LC_MEASUREMENT",
            "LC_MESSAGES",
            "LC_MONETARY",
            "LC_NAME",
            "LC_NUMERIC",
            "LC_PAPER",
            "LC_TELEPHONE",
            "LC_TIME",
            "LOGNAME",
            "PATH",
            "SHELL",
            "TEMP",
            "TERM",
            "TMP",
            "TMPDIR",
            "USER",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ];
        let withheld = [
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "HOMEBREW_GITHUB_API_TOKEN",
            "LANGUAGE",
            "LC_",
            "LC_ALL_",
            "LC_GITHUB_TOKEN",
            "LD_PRELOAD",
            "MY_LC_ALL",
            "NODE_OPTIONS",
            "OPENAI_API_KEY",
            "PWD",
            "SSH_AUTH_SOCK",
            "XDG_RUNTIME_DIR",
            "home",
        ];
        let user: Vec<_> = inherited
            .iter()
            .chain(&withheld)
            .map(|name| (*name, *name))
            .collect();
        let names: Vec<_> = environment("", &user)
            .unwrap()
            .into_iter()
            .map(|(name, value)| {
                assert_eq!(name, value);
                name
            })
            .collect();
        assert_eq!(names, inherited);
    }

    #[test]
    fn the_values_of_the_entry_are_added_and_win() {
        let entry = "env = { TOKEN = \"${env:MINE}\", PATH = \"/entry\", TEXT = \"$HOME\" }";
        let user = [("MINE", "value"), ("PATH", "/user"), ("OTHER", "x")];
        let expected = [("PATH", "/entry"), ("TEXT", "$HOME"), ("TOKEN", "value")];
        assert_eq!(
            environment(entry, &user).unwrap(),
            expected.map(|(name, value)| (name.to_string(), value.to_string()))
        );
    }

    #[test]
    fn a_reference_to_a_missing_variable_is_an_error() {
        let error = environment("env = { TOKEN = \"${env:MINE}\" }", &[]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the environment variable `MINE` is not set"
        );
    }
}
