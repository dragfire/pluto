use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, Copy)]
enum Flag {
    Server,
    Wezterm,
    Tmux,
    Artifacts,
}

impl Flag {
    fn name(self) -> &'static str {
        match self {
            Self::Server => "--server",
            Self::Wezterm => "--wezterm",
            Self::Tmux => "--tmux",
            Self::Artifacts => "--artifacts",
        }
    }
}

impl TryFrom<&OsStr> for Flag {
    type Error = ArgumentError;

    fn try_from(value: &OsStr) -> Result<Self, Self::Error> {
        match value.to_str() {
            Some("--server") => Ok(Self::Server),
            Some("--wezterm") => Ok(Self::Wezterm),
            Some("--tmux") => Ok(Self::Tmux),
            Some("--artifacts") => Ok(Self::Artifacts),
            Some(_) | None => Err(ArgumentError::Unknown(value.to_owned())),
        }
    }
}

#[derive(Debug)]
enum ArgumentError {
    Unknown(OsString),
    MissingValue(Flag),
    Duplicate(Flag),
    Required(Flag),
}

impl fmt::Display for ArgumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(value) => {
                write!(formatter, "unknown terminal comparison option {value:?}")
            }
            Self::MissingValue(flag) => write!(formatter, "{} requires a path", flag.name()),
            Self::Duplicate(flag) => {
                write!(formatter, "{} was supplied more than once", flag.name())
            }
            Self::Required(flag) => write!(formatter, "{} is required", flag.name()),
        }
    }
}

impl std::error::Error for ArgumentError {}

#[derive(Debug)]
struct Options {
    server: PathBuf,
    wezterm: PathBuf,
    tmux: Option<PathBuf>,
    artifacts: Option<PathBuf>,
}

impl Options {
    fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Self, ArgumentError> {
        let mut arguments = arguments.into_iter();
        let mut server = None;
        let mut wezterm = None;
        let mut tmux = None;
        let mut artifacts = None;
        while let Some(argument) = arguments.next() {
            let flag = Flag::try_from(argument.as_os_str())?;
            let value = arguments.next().ok_or(ArgumentError::MissingValue(flag))?;
            if value.is_empty() || value.to_str().is_some_and(|value| value.starts_with("--")) {
                return Err(ArgumentError::MissingValue(flag));
            }
            let slot = match flag {
                Flag::Server => &mut server,
                Flag::Wezterm => &mut wezterm,
                Flag::Tmux => &mut tmux,
                Flag::Artifacts => &mut artifacts,
            };
            if slot.is_some() {
                return Err(ArgumentError::Duplicate(flag));
            }
            *slot = Some(PathBuf::from(value));
        }
        Ok(Self {
            server: server.ok_or(ArgumentError::Required(Flag::Server))?,
            wezterm: wezterm.ok_or(ArgumentError::Required(Flag::Wezterm))?,
            tmux,
            artifacts,
        })
    }

    fn command(&self, repository: &Path, invocation: &Path) -> Command {
        let mut command = Command::new("python3");
        command
            .current_dir(repository)
            .arg(repository.join("scripts/experiments/wezterm-headless/run_driver_sequences.py"))
            .arg("--check")
            .arg("--server")
            .arg(invocation.join(&self.server))
            .arg("--wezterm")
            .arg(invocation.join(&self.wezterm));
        if let Some(tmux) = &self.tmux {
            command.arg("--tmux").arg(invocation.join(tmux));
        }
        if let Some(artifacts) = &self.artifacts {
            command.arg("--artifacts").arg(invocation.join(artifacts));
        }
        command
    }
}

pub(super) fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("terminal comparison: {error}");
            return ExitCode::FAILURE;
        }
    };
    let invocation = match std::env::current_dir() {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("terminal comparison: reading invocation directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    match options.command(&repository, &invocation).status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!("terminal comparison failed: {status}");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("terminal comparison: starting capture runner: {error}");
            ExitCode::FAILURE
        }
    }
}
