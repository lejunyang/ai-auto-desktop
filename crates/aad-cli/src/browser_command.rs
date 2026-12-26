use crate::{browser_record, browser_script, failure, table_data, EXIT_FAILED, EXIT_OK};
use clap::Subcommand;
use serde_json::Value;
mod download;
mod read;

#[derive(Subcommand)]
pub enum Command {
    /// Select local files in a Chromium file chooser that is already open.
    ChooseFiles(crate::desk::open_picker::Args),
    /// Select an existing directory in the page's open system directory chooser.
    ChooseDirectory(crate::desk::open_picker::DirectoryArgs),
    /// Choose a new destination in a Chromium Save As dialog that is already open.
    SaveAs(crate::desk::open_picker::SaveArgs),
    /// Read a page's text, outline, or several named fields in one observation.
    Read(read::Args),
    /// Download and verify the ready file from one identified task in a session-owned browser.
    DownloadExport(download::Args),
    /// List open Chromium pages and their page IDs.
    Pages {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        /// Include the CDP window ID and state when available. Does not indicate focus or the selected tab.
        #[arg(long)]
        windows: bool,
    },
    /// Run JavaScript using the AAD page API.
    Script(browser_script::Args),
    /// Record actions, page changes, screenshots and network evidence.
    #[command(subcommand)]
    Record(browser_record::Command),
    /// Read a paginated or scrolling Chromium table, optionally writing a CSV.
    CollectTable(table_data::CollectArgs),
}

pub fn run(command: &Command) -> (Value, u8) {
    match command {
        Command::ChooseFiles(args) => crate::desk::open_picker::choose(args),
        Command::ChooseDirectory(args) => crate::desk::open_picker::choose_directory(args),
        Command::SaveAs(args) => crate::desk::open_picker::save(args),
        Command::Read(args) => match read::run(args) {
            Ok(value) => (value, EXIT_OK),
            Err(error) => (error, EXIT_FAILED),
        },
        Command::DownloadExport(args) => match download::run(args) {
            Ok(report) => (report, EXIT_OK),
            Err(error) => (error, EXIT_FAILED),
        },
        Command::Pages { cdp_port, windows } => record(&browser_record::Command::Targets {
            cdp_port: *cdp_port,
            windows: *windows,
        }),
        Command::Script(args) => script(args),
        Command::Record(args) => record(args),
        Command::CollectTable(args) => table_data::outcome(table_data::collect(args)),
    }
}

pub fn script(args: &browser_script::Args) -> (Value, u8) {
    match browser_script::run(args) {
        Ok(value) => (value, EXIT_OK),
        Err(error) => (error, EXIT_FAILED),
    }
}

pub fn record(command: &browser_record::Command) -> (Value, u8) {
    if let browser_record::Command::Start(start) = command {
        if let Err(error) = start.check_launch() {
            return (
                serde_json::json!({"status":"error","error":error}),
                EXIT_FAILED,
            );
        }
    }
    match browser_record::run(command) {
        Ok(value) => (value, EXIT_OK),
        Err(error) => {
            if let Some(problem) = error.downcast_ref::<aad_browser::recording::StepsInconsistent>()
            {
                return (
                    failure(
                        "RECORDING.STEPS_INCONSISTENT",
                        &problem.0.message(),
                        Some(problem.0.report()),
                    ),
                    EXIT_FAILED,
                );
            }
            if let Some(problem) =
                error.downcast_ref::<aad_browser::recording::EvidenceInconsistent>()
            {
                return (
                    failure(
                        "RECORDING.EVIDENCE_INCONSISTENT",
                        &problem.0.message(),
                        Some(problem.0.report()),
                    ),
                    EXIT_FAILED,
                );
            }
            if let Some(automation) = error.downcast_ref::<aad_core::AutomationError>() {
                let details = (!automation.details.is_empty())
                    .then(|| Value::Object(automation.details.clone()));
                return (
                    failure(&automation.code, &automation.message, details),
                    EXIT_FAILED,
                );
            }
            let mut payload = failure("BROWSER.RECORDING_FAILED", &error.to_string(), None);
            if let Some(conflict) = error.downcast_ref::<aad_browser::launch::ProfileConflict>() {
                let allow_close = crate::execution::floor(None)
                    != Some(aad_control::background::Execution::Background);
                payload["error"]["hint"] = conflict.cli_hint(allow_close).into();
            } else if let Some(attach) = error.downcast_ref::<aad_browser::cdp::AttachFailure>() {
                attach.add_diagnostics(&mut payload["error"],
                    "Check the browser's CDP port and retry `aad browser record targets --cdp-port <port>`. To inspect existing windows without CDP, use `aad apps` then `aad describe <resource_id>`.");
            }
            (payload, EXIT_FAILED)
        }
    }
}
