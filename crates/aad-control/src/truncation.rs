//! Why an observation is incomplete, and what recovers a complete one.
//!
//! A truncated capture never authorizes input. The refusal carries the
//! provider's own `truncation_reasons` and the node budget it was captured
//! with, so every entry point names the limit that was actually hit: a tree
//! deeper than the depth limit needs a capture rooted lower, not more nodes.

use crate::MAX_NODES;
use serde_json::Value;

/// When a window action can follow a scoped recapture. The scope root and
/// its descendants are actionable; ancestors of a deeper root are context.
pub const WINDOW_ACTION: &str = "An action on the window itself needs the window inside the new \
capture's actionable scope and that capture complete: try view.scope_target set to the observed \
window. When the window comes back only as read-only context of a deeper subtree, or the \
recapture is still truncated, window actions stay refused.";

/// The limits named by the `details` of CONTROL.OBSERVATION_TRUNCATED.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Truncation {
    /// The provider stopped descending; its depth limit when it gave one.
    pub max_depth: Option<Option<u64>>,
    /// The capture ran out of its node budget.
    pub max_nodes: Option<u64>,
    /// The application changed or failed to list children while it was read.
    pub unstable: bool,
    /// No reason was given, or one this layer does not know.
    pub unexplained: bool,
}

impl Truncation {
    pub fn from_details(details: &Value) -> Self {
        let budget = details["max_nodes"].as_u64();
        let mut found = Self::default();
        let reasons = details["truncation_reasons"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for reason in reasons {
            let limit = reason["limit"].as_u64();
            match reason["code"].as_str() {
                Some("max_depth") => {
                    found.max_depth = Some(found.max_depth.flatten().or(limit));
                }
                Some("max_nodes") => found.max_nodes = found.max_nodes.or(limit).or(budget),
                Some("child_count_changed" | "children_unavailable") => found.unstable = true,
                _ => found.unexplained = true,
            }
        }
        if reasons.is_empty() {
            found.unexplained = true;
        }
        found
    }

    /// The node budget is spent and cannot be raised any further.
    fn budget_spent(&self) -> bool {
        self.max_nodes
            .is_some_and(|limit| limit >= MAX_NODES as u64)
    }

    /// What stopped the capture, in the provider's own limits.
    pub fn facts(&self) -> String {
        let mut parts = Vec::new();
        match self.max_depth {
            Some(Some(limit)) => parts.push(format!(
                "the element tree is deeper than the capture depth limit (max_depth {limit})"
            )),
            Some(None) => {
                parts.push("the element tree is deeper than the capture depth limit".into())
            }
            None => {}
        }
        if let Some(limit) = self.max_nodes {
            parts.push(format!(
                "the capture used its whole node budget (max_nodes {limit})"
            ));
        } else if self.max_depth.is_some() {
            parts.push("the node budget was not the limit".into());
        }
        if self.unstable {
            parts.push(
                "the application changed or did not list some children while it was read".into(),
            );
        }
        if self.unexplained {
            parts.push("the provider did not name a limit it knows".into());
        }
        format!("the capture stopped early: {}.", parts.join("; "))
    }

    /// Whether only a capture rooted lower can complete it: raising the node
    /// budget does not lift a depth limit, and a spent budget cannot be raised.
    pub fn needs_scope(&self) -> bool {
        self.max_depth.is_some() || self.budget_spent()
    }

    /// The next step in protocol terms, shared by `aad control` and MCP.
    pub fn recovery(&self) -> String {
        let mut steps = Vec::new();
        if self.needs_scope() {
            let cause = if self.max_depth.is_some() {
                "Raising max_nodes does not lift max_depth."
            } else {
                "max_nodes is already at its 2000 maximum."
            };
            steps.push(format!(
                "{cause} Observe again with view.scope_target set to an observed node that contains \
the element: the capture restarts its depth count at that node, nodes outside it come back as \
read-only context, and the new observation's targets are the ones to act on. {WINDOW_ACTION} \
A provider that cannot capture a subtree answers CONTROL.SCOPE_UNSUPPORTED."
            ));
        } else if self.max_nodes.is_some() {
            steps.push(format!(
                "Raise max_nodes (up to {MAX_NODES}), or observe with view.scope_target set to an \
observed node that contains the element."
            ));
        }
        if self.unstable {
            steps.push("Observe again once the interface stops changing.".into());
        }
        if self.unexplained && steps.is_empty() {
            steps.push(
                "Observe again; if it stays incomplete, observe with view.scope_target set to an \
observed node that contains the element. A provider that cannot capture a subtree answers \
CONTROL.SCOPE_UNSUPPORTED."
                    .into(),
            );
        }
        steps.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(reasons: Value, budget: u64) -> Truncation {
        Truncation::from_details(&json!({"truncation_reasons": reasons, "max_nodes": budget}))
    }

    #[test]
    fn a_depth_limit_never_asks_for_more_nodes() {
        let found = of(
            json!([{"code":"max_depth","node_id":"n40","limit":32}]),
            2000,
        );
        assert_eq!(found.max_depth, Some(Some(32)));
        assert_eq!(found.max_nodes, None);
        assert!(found.facts().contains("max_depth 32"));
        assert!(found.facts().contains("node budget was not the limit"));
        let recovery = found.recovery();
        assert!(recovery.contains("does not lift max_depth"));
        assert!(recovery.contains("view.scope_target"));
        assert!(!recovery.contains("Raise max_nodes"));
        // A window-rooted recapture may still authorize a window action.
        assert!(recovery.contains(WINDOW_ACTION));
        assert!(!recovery.contains("cannot give"));
    }

    #[test]
    fn a_node_budget_is_raised_until_it_is_spent() {
        let below = of(json!([{"code":"max_nodes","limit":300}]), 300);
        assert!(below.facts().contains("max_nodes 300"));
        assert!(below.recovery().starts_with("Raise max_nodes (up to 2000)"));
        let spent = of(
            json!([{"code":"max_nodes","node_id":"n9","limit":2000}]),
            2000,
        );
        assert!(spent.recovery().contains("already at its 2000 maximum"));
        assert!(!spent.recovery().contains("Raise max_nodes"));
        // A reason without its own limit falls back to the observation's budget.
        assert_eq!(of(json!([{"code":"max_nodes"}]), 700).max_nodes, Some(700));
    }

    #[test]
    fn several_reasons_keep_their_own_limits() {
        let found = of(
            json!([{"code":"max_depth","node_id":"n3","limit":32},
                   {"code":"max_nodes","node_id":"n7","limit":500},
                   {"code":"child_count_changed","node_id":"n1"}]),
            500,
        );
        let facts = found.facts();
        assert!(facts.contains("max_depth 32"), "{facts}");
        assert!(facts.contains("max_nodes 500"), "{facts}");
        assert!(facts.contains("changed"), "{facts}");
        let recovery = found.recovery();
        assert!(recovery.contains("does not lift max_depth"));
        assert!(recovery.contains("stops changing"));
    }

    #[test]
    fn missing_or_unknown_reasons_get_a_general_recovery() {
        for details in [
            json!({"max_nodes": 2000}),
            json!({"truncation_reasons": [], "max_nodes": 2000}),
            json!({"truncation_reasons": [{"code":"focused_branch_limit"}], "max_nodes": 2000}),
        ] {
            let found = Truncation::from_details(&details);
            assert!(found.unexplained, "{details}");
            assert!(!found.needs_scope(), "{details}");
            assert!(!found.facts().contains("budget"), "{details}");
            assert!(found.recovery().starts_with("Observe again"), "{details}");
            assert!(!found.recovery().contains("Raise max_nodes"), "{details}");
        }
    }
}
