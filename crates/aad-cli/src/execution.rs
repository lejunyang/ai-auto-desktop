//! Whether what a command does may disturb the person at this computer.
use aad_control::background::Execution;

/// Set to `background`, no command of this process may, whatever its options
/// say. It only tightens: `foreground` here leaves an option's word alone.
const VARIABLE: &str = "AAD_EXECUTION";

/// What the environment asks for. The command line checks this before it does
/// anything: a misspelt value must not run in front of the person.
pub fn environment() -> Result<Option<Execution>, String> {
    match std::env::var(VARIABLE) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => value
            .parse()
            .map(Some)
            .map_err(|error| format!("{VARIABLE}: {error}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!("{VARIABLE}: {error}")),
    }
}

/// The least a session of this process has to keep to.
pub fn floor(option: Option<Execution>) -> Option<Execution> {
    Execution::stricter(option, environment().unwrap_or(Some(Execution::Background)))
}
