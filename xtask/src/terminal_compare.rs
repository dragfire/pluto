use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, Copy)]
enum Flag {
    Server,
    Wezterm,
    Tmux,
    Pluto,
    Artifacts,
}

impl Flag {
    fn name(self) -> &'static str {
        match self {
            Self::Server => "--server",
            Self::Wezterm => "--wezterm",
            Self::Tmux => "--tmux",
            Self::Pluto => "--pluto",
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
            Some("--pluto") => Ok(Self::Pluto),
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
    Inapplicable(Flag, Gate),
}

impl fmt::Display for ArgumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(value) => {
                write!(formatter, "unknown terminal gate option {value:?}")
            }
            Self::MissingValue(flag) => write!(formatter, "{} requires a path", flag.name()),
            Self::Duplicate(flag) => {
                write!(formatter, "{} was supplied more than once", flag.name())
            }
            Self::Required(flag) => write!(formatter, "{} is required", flag.name()),
            Self::Inapplicable(flag, gate) => {
                write!(
                    formatter,
                    "{} is not supported by {}",
                    flag.name(),
                    gate.name()
                )
            }
        }
    }
}

impl std::error::Error for ArgumentError {}

#[derive(Debug, Clone, Copy)]
pub(super) enum Gate {
    Comparison,
    Process,
    Lifecycle,
    Cancellation,
}

impl Gate {
    fn name(self) -> &'static str {
        match self {
            Self::Comparison => "terminal-compare",
            Self::Process => "terminal-process",
            Self::Lifecycle => "terminal-lifecycle",
            Self::Cancellation => "terminal-cancel",
        }
    }
}

#[derive(Debug)]
enum Runner {
    Comparison { tmux: Option<PathBuf> },
    Process { pluto: PathBuf },
    Lifecycle { pluto: PathBuf },
    Cancellation { pluto: PathBuf },
}

impl Runner {
    fn script(&self) -> &'static str {
        match self {
            Self::Comparison { .. } => "run_driver_sequences.py",
            Self::Process { .. } => "run_process.py",
            Self::Lifecycle { .. } => "run_interruptions.py",
            Self::Cancellation { .. } => "run_cancellation.py",
        }
    }
}

#[derive(Debug)]
struct Options {
    server: PathBuf,
    wezterm: PathBuf,
    runner: Runner,
    artifacts: Option<PathBuf>,
}

impl Options {
    fn parse(
        gate: Gate,
        arguments: impl IntoIterator<Item = OsString>,
    ) -> Result<Self, ArgumentError> {
        let mut arguments = arguments.into_iter();
        let mut server = None;
        let mut wezterm = None;
        let mut tmux = None;
        let mut pluto = None;
        let mut artifacts = None;
        while let Some(argument) = arguments.next() {
            let flag = Flag::try_from(argument.as_os_str())?;
            match (gate, flag) {
                (Gate::Comparison, Flag::Pluto)
                | (Gate::Process | Gate::Lifecycle | Gate::Cancellation, Flag::Tmux) => {
                    return Err(ArgumentError::Inapplicable(flag, gate));
                }
                (Gate::Comparison, Flag::Server | Flag::Wezterm | Flag::Tmux | Flag::Artifacts)
                | (
                    Gate::Process | Gate::Lifecycle | Gate::Cancellation,
                    Flag::Server | Flag::Wezterm | Flag::Pluto | Flag::Artifacts,
                ) => {}
            }
            let value = arguments.next().ok_or(ArgumentError::MissingValue(flag))?;
            if value.is_empty() || value.to_str().is_some_and(|value| value.starts_with("--")) {
                return Err(ArgumentError::MissingValue(flag));
            }
            let slot = match flag {
                Flag::Server => &mut server,
                Flag::Wezterm => &mut wezterm,
                Flag::Tmux => &mut tmux,
                Flag::Pluto => &mut pluto,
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
            runner: match gate {
                Gate::Comparison => Runner::Comparison { tmux },
                Gate::Process => Runner::Process {
                    pluto: pluto.ok_or(ArgumentError::Required(Flag::Pluto))?,
                },
                Gate::Lifecycle => Runner::Lifecycle {
                    pluto: pluto.ok_or(ArgumentError::Required(Flag::Pluto))?,
                },
                Gate::Cancellation => Runner::Cancellation {
                    pluto: pluto.ok_or(ArgumentError::Required(Flag::Pluto))?,
                },
            },
            artifacts,
        })
    }

    fn command(&self, repository: &Path, invocation: &Path) -> Command {
        let mut command = Command::new("python3");
        command
            .current_dir(repository)
            .arg(
                repository
                    .join("scripts/experiments/wezterm-headless")
                    .join(self.runner.script()),
            )
            .arg("--check")
            .arg("--server")
            .arg(invocation.join(&self.server))
            .arg("--wezterm")
            .arg(invocation.join(&self.wezterm));
        match &self.runner {
            Runner::Comparison { tmux } => {
                if let Some(tmux) = tmux {
                    command.arg("--tmux").arg(invocation.join(tmux));
                }
            }
            Runner::Process { pluto }
            | Runner::Lifecycle { pluto }
            | Runner::Cancellation { pluto } => {
                command.arg("--pluto").arg(invocation.join(pluto));
            }
        }
        if let Some(artifacts) = &self.artifacts {
            command.arg("--artifacts").arg(invocation.join(artifacts));
        }
        command
    }
}

pub(super) fn run(gate: Gate, arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let options = match Options::parse(gate, arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{}: {error}", gate.name());
            return ExitCode::FAILURE;
        }
    };
    let invocation = match std::env::current_dir() {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("{}: reading invocation directory: {error}", gate.name());
            return ExitCode::FAILURE;
        }
    };
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    match options.command(&repository, &invocation).status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!("{} failed: {status}", gate.name());
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{}: starting capture runner: {error}", gate.name());
            ExitCode::FAILURE
        }
    }
}
