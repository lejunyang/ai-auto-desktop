//! A combo's public name is sometimes a fixed label. Keep its selection,
//! the ordered native rows and the parent chain with the observed record.
use super::*;

pub(super) const MAX_OPTION: usize = 1024;
pub(super) const MAX_ROWS: usize = 100;

#[doc(hidden)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Combo {
    pub(super) process_id: u32,
    /// From the control's immediate parent to the application, inclusive.
    pub(super) parents: Vec<NativeRef>,
    pub(super) target: NativeRef,
    pub(super) menu: NativeRef,
    pub(super) rows: Vec<Row>,
    pub(super) current: NativeRef,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Row {
    pub native: NativeRef,
    pub label: String,
    pub enabled: bool,
}

pub(super) fn valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.chars().count() <= MAX_OPTION
        && !label.chars().any(char::is_control)
}

pub(super) fn unavailable() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "select needs a closed, single-select GTK 3 combo with a complete observed list on X11",
    )
}

impl Combo {
    pub(super) fn index(&self, option: &str) -> Result<usize, AutomationError> {
        let mut matches = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.label == option);
        let (index, row) = matches.next().ok_or_else(|| {
            driver_error(
                "DRIVER.NOT_FOUND",
                "option was not present in the observed combo",
            )
        })?;
        // Disabled names still count when establishing uniqueness.
        if matches.next().is_some() {
            return Err(driver_error(
                "DRIVER.AMBIGUOUS",
                "option label is not unique in the observed combo",
            ));
        }
        if !row.enabled {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "the observed option is disabled",
            ));
        }
        Ok(index)
    }

    pub(super) fn publish(&self, node: &mut Value) {
        node["options"] = json!(self.rows.iter().map(|row| &row.label).collect::<Vec<_>>());
        if let Some(current) = self.rows.iter().find(|row| row.native == self.current) {
            node["value"] = json!(current.label);
        }
    }
}
