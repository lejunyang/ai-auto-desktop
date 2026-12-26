//! GTK 3 exposes a closed combo as ComboBox → hidden Menu → MenuItems.
//! Selection belongs to the combo, but its indices address the menu's rows.
use super::super::{
    selection::{self, Row, MAX_ROWS},
    stale, Combo,
};
use super::*;
use atspi::proxy::selection::SelectionProxy;
use atspi::Role;

fn x11() -> bool {
    !crate::wayland_portal::is_wayland_session()
        && std::env::var_os("DISPLAY").is_some_and(|s| !s.is_empty())
}

pub(super) fn gtk_attributes(attrs: &std::collections::HashMap<String, String>) -> bool {
    attrs.get("toolkit").is_some_and(|name| name == "gtk") && !table::protected_attributes(attrs)
}

pub(super) fn qualifies(role: Role, states: atspi::StateSet, count: i32) -> bool {
    if [
        State::Busy,
        State::Defunct,
        State::Editable,
        State::Expanded,
        State::Expandable,
        State::HasPopup,
        State::Indeterminate,
        State::Invalid,
        State::Multiselectable,
        State::Pressed,
        State::ReadOnly,
        State::Stale,
        State::Transient,
    ]
    .into_iter()
    .any(|state| states.contains(state))
    {
        return false;
    }
    let enabled = states.contains(State::Enabled);
    let sensitive = states.contains(State::Sensitive);
    let visible = states.contains(State::Visible);
    let showing = states.contains(State::Showing);
    match role {
        Role::ComboBox => count == 1 && enabled && sensitive && visible && showing,
        Role::Menu => {
            (1..=MAX_ROWS as i32).contains(&count) && enabled && sensitive && !visible && !showing
        }
        Role::MenuItem => {
            count == 0
                && enabled == sensitive
                && visible
                && !showing
                && states.contains(State::Selectable)
        }
        _ => false,
    }
}

fn candidate(
    snapshot: &BackendSnapshot,
    children: &[Vec<usize>],
    index: usize,
    current: NativeRef,
    process_id: u32,
) -> Option<Combo> {
    let nodes = &snapshot.nodes;
    let target = &nodes[index].native;
    let member = |i: usize, role: &str| {
        let node = &nodes[i];
        (node.role == role
            && node.native.bus_name == target.bus_name
            && node.states.get("combo_member") == Some(&Some(true))
            && node.states.get("protected") == Some(&Some(false))
            && node.provenance.get("focus_context") != Some(&Value::Bool(true)))
        .then_some(node)
    };
    member(index, "combo_box")?;
    let &[menu_index] = children[index].as_slice() else {
        return None;
    };
    let menu = member(menu_index, "menu")?.native.clone();
    let indices = &children[menu_index];
    if !(1..=MAX_ROWS).contains(&indices.len()) {
        return None;
    }
    let mut parents = Vec::new();
    let mut child = index;
    while let Some(parent) = nodes[child].parent_index {
        if parent >= child || nodes[parent].native.bus_name != target.bus_name {
            return None;
        }
        parents.push(nodes[parent].native.clone());
        child = parent;
    }
    if parents.last()?.object_path != snapshot.application.get("object_path")?.as_str()?
        || target.bus_name != snapshot.application.get("bus_name")?.as_str()?
    {
        return None;
    }
    let mut paths = BTreeSet::new();
    let mut rows = Vec::new();
    for &i in indices {
        let row = member(i, "menu_item")?;
        let label = row.name.as_deref()?;
        if !children[i].is_empty()
            || !selection::valid_label(label)
            || !paths.insert(&row.native.object_path)
        {
            return None;
        }
        rows.push(Row {
            native: row.native.clone(),
            label: label.into(),
            enabled: row.states.get("enabled").copied().flatten()?,
        });
    }
    if !rows.iter().any(|row| row.native == current && row.enabled) {
        return None;
    }
    Some(Combo {
        process_id,
        parents,
        target: target.clone(),
        menu,
        rows,
        current,
    })
}

fn invalid_combo() -> AutomationError {
    stale("GTK combo identity, selection or option list is no longer verifiable")
}

fn uncertain(error: AutomationError, phase: &str) -> AutomationError {
    error
        .with_effect("unknown")
        .with_retryable(false)
        .with_detail("dispatch_started", json!(true))
        .with_detail("phase", json!("post_dispatch"))
        .with_detail("readback", json!(phase))
}

async fn selected(proxy: &SelectionProxy<'_>) -> Result<NativeRef, AutomationError> {
    // The generated nselected_children accessor uses a different wire spelling.
    if proxy
        .inner()
        .get_property::<i32>("NSelectedChildren")
        .await
        .map_err(|_| invalid_combo())?
        != 1
    {
        return Err(invalid_combo());
    }
    proxy
        .get_selected_child(0)
        .await
        .map(LinuxBackend::native)
        .map_err(|_| invalid_combo())
}

impl LinuxBackend {
    async fn selection_proxy<'a>(
        &'a self,
        target: &'a NativeRef,
    ) -> Result<SelectionProxy<'a>, AutomationError> {
        SelectionProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|b| b.path(target.object_path.as_str()))
            .map_err(|_| invalid_combo())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|_| invalid_combo())
    }

    pub(super) fn gtk_combos(
        &self,
        snapshot: &BackendSnapshot,
        deadline: Instant,
    ) -> Result<BTreeMap<usize, Combo>, AutomationError> {
        let mut result = BTreeMap::new();
        let app = &snapshot.application;
        if !x11()
            || snapshot.truncated
            || app.get("toolkit_name").and_then(Value::as_str) != Some("gtk")
            || !app
                .get("toolkit_version")
                .and_then(Value::as_str)
                .is_some_and(|v| v.starts_with("3."))
        {
            return Ok(result);
        }
        let Some(pid) = app
            .get("process_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&p| p > 0)
        else {
            return Ok(result);
        };
        let mut children = vec![Vec::new(); snapshot.nodes.len()];
        for (i, node) in snapshot.nodes.iter().enumerate() {
            if let Some(parent) = node.parent_index.filter(|&p| p < i) {
                children[parent].push(i);
            }
        }
        for (i, node) in snapshot.nodes.iter().enumerate() {
            if node.role != "combo_box"
                || node.states.get("combo_member") != Some(&Some(true))
                || app.get("bus_name").and_then(Value::as_str)
                    != Some(node.native.bus_name.as_str())
            {
                continue;
            }
            let observed = self.bounded_read(deadline, async {
                let proxy = self.selection_proxy(&node.native).await?;
                let combo = candidate(snapshot, &children, i, selected(&proxy).await?, pid)
                    .ok_or_else(invalid_combo)?;
                // A normal snapshot may silently skip a null child (separator).
                // Never translate the resulting shortened list to row numbers.
                self.verify_order(&combo).await?;
                Ok(combo)
            });
            self.check_cancelled(false)?;
            remaining(deadline, false)?;
            if let Ok(combo) = observed {
                result.insert(i, combo);
            }
        }
        Ok(result)
    }

    async fn verify_order(&self, combo: &Combo) -> Result<(), AutomationError> {
        let menu = self.accessible_async(&combo.menu).await?;
        let rows = menu.get_children().await.map_err(|_| invalid_combo())?;
        if !rows
            .into_iter()
            .map(Self::native)
            .eq(combo.rows.iter().map(|row| row.native.clone()))
            || menu.child_count().await.map_err(|_| invalid_combo())? != combo.rows.len() as i32
        {
            return Err(invalid_combo());
        }
        Ok(())
    }

    async fn verify_member<'a>(
        &'a self,
        native: &'a NativeRef,
        parent: &NativeRef,
        role: Role,
        enabled: bool,
    ) -> Result<AccessibleProxy<'a>, AutomationError> {
        let a = self.accessible_async(native).await?;
        let failed = |_| invalid_combo();
        let states = a.get_state().await.map_err(failed)?;
        if a.get_role().await.map_err(failed)? != role
            || !qualifies(role, states, a.child_count().await.map_err(failed)?)
            || states.contains(State::Enabled) != enabled
            || Self::native(a.parent().await.map_err(failed)?) != *parent
            || !gtk_attributes(&a.get_attributes().await.map_err(failed)?)
        {
            return Err(invalid_combo());
        }
        Ok(a)
    }

    async fn verify_combo(
        &self,
        combo: &Combo,
        index: usize,
        expected: &NativeRef,
        proxy: &SelectionProxy<'_>,
    ) -> Result<(), AutomationError> {
        let failed = |_| invalid_combo();
        if !x11()
            || self.process_id_async(&combo.target.bus_name).await != Some(combo.process_id)
            || selected(proxy).await? != *expected
        {
            return Err(invalid_combo());
        }
        let target = self
            .verify_member(&combo.target, &combo.parents[0], Role::ComboBox, true)
            .await?;
        let interfaces = target.get_interfaces().await.map_err(failed)?;
        if !interfaces.contains(Interface::Selection)
            || interfaces.contains(Interface::EditableText)
            || Self::native(target.get_application().await.map_err(failed)?)
                != *combo.parents.last().ok_or_else(invalid_combo)?
            || Self::native(target.get_child_at_index(0).await.map_err(failed)?) != combo.menu
        {
            return Err(invalid_combo());
        }
        for pair in combo.parents.windows(2) {
            let parent = self.accessible_async(&pair[0]).await?;
            if Self::native(parent.parent().await.map_err(failed)?) != pair[1] {
                return Err(invalid_combo());
            }
        }
        // Read the desired row last so even on a long menu its eligibility
        // and exact label are checked close to dispatch.
        for i in (0..combo.rows.len()).filter(|&i| i != index).chain([index]) {
            let row = &combo.rows[i];
            let item = self
                .verify_member(&row.native, &combo.menu, Role::MenuItem, row.enabled)
                .await?;
            if item.get_index_in_parent().await.map_err(failed)? != i as i32
                || item.name().await.map_err(failed)? != row.label
            {
                return Err(invalid_combo());
            }
        }
        let menu = self
            .verify_member(&combo.menu, &combo.target, Role::Menu, true)
            .await?;
        self.verify_order(combo).await?;
        // The operation accepts only an index. Pin the exact row again after
        // reading the full list and immediately before giving GTK that index.
        if selected(proxy).await? != *expected
            || Self::native(
                menu.get_child_at_index(index as i32)
                    .await
                    .map_err(failed)?,
            ) != combo.rows[index].native
        {
            return Err(invalid_combo());
        }
        Ok(())
    }

    pub(super) fn select_gtk_option(
        &self,
        combo: &Combo,
        index: usize,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let row = combo
            .rows
            .get(index)
            .filter(|row| row.enabled)
            .ok_or_else(invalid_combo)?;
        let proxy = self.bounded_read(deadline, self.selection_proxy(&combo.target))?;
        self.bounded_read(
            deadline,
            self.verify_combo(combo, index, &combo.current, &proxy),
        )?;
        self.check_cancelled(false)?;
        remaining(deadline, false)?;
        if row.native == combo.current {
            return Ok(json!({"dispatched":false,"no_op":true,"selected":row.label}));
        }
        let accepted = self
            .bounded_read(deadline, async {
                proxy.select_child(index as i32).await.map_err(|_| {
                    driver_error(
                        "DRIVER.UNKNOWN_EFFECT",
                        "Selection.SelectChild failed after dispatch",
                    )
                })
            })
            .map_err(|e| uncertain(e, "dispatch"))?;
        if !accepted {
            return Err(uncertain(
                driver_error(
                    "DRIVER.UNKNOWN_EFFECT",
                    "Selection.SelectChild was not accepted",
                ),
                "dispatch",
            ));
        }
        for stage in ["immediate", "settled"] {
            self.bounded_read(deadline, async {
                if stage == "settled" {
                    async_io::Timer::after(Duration::from_millis(200)).await;
                }
                self.verify_combo(combo, index, &row.native, &proxy)
                    .await
                    .map_err(|_| {
                        driver_error(
                            "DRIVER.UNKNOWN_EFFECT",
                            "the selected option could not be confirmed",
                        )
                    })?;
                self.check_cancelled(true)?;
                remaining(deadline, true)?;
                Ok(())
            })
            .map_err(|e| uncertain(e, stage))?;
        }
        Ok(
            json!({"native_interface":"Selection.select_child","dispatched":true,"no_op":false,"selected":row.label}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_current_selection_must_belong_to_the_same_application_tree() {
        let node = |role: &str, path: &str, parent| BackendNode {
            native: NativeRef {
                bus_name: ":1.4".into(),
                object_path: path.into(),
            },
            role: role.into(),
            parent_index: parent,
            name: Some(path.into()),
            description: None,
            value: None,
            bounds: None,
            attributes: BTreeMap::new(),
            states: BTreeMap::from([
                ("combo_member".into(), Some(true)),
                ("enabled".into(), Some(true)),
                ("protected".into(), Some(false)),
            ]),
            actions: vec![],
            provenance: Map::new(),
        };
        let mut snapshot = BackendSnapshot {
            application: Map::from_iter([
                ("bus_name".into(), json!(":1.4")),
                ("object_path".into(), json!("/app")),
            ]),
            nodes: vec![
                node("application", "/app", None),
                node("combo_box", "/combo", Some(0)),
                node("menu", "/menu", Some(1)),
                node("menu_item", "/first", Some(2)),
                node("menu_item", "/second", Some(2)),
            ],
            truncated: false,
            truncation_reasons: vec![],
            qt_x11_windows: None,
        };
        let children = [vec![1], vec![2], vec![3, 4], vec![], vec![]];
        let current = snapshot.nodes[3].native.clone();
        let combo = |s: &BackendSnapshot| candidate(s, &children, 1, current.clone(), 42);
        assert!(combo(&snapshot).is_some());
        assert!(candidate(
            &snapshot,
            &children,
            1,
            node("menu_item", "/other", None).native,
            42
        )
        .is_none());
        for index in 0..snapshot.nodes.len() {
            let mut embedded = snapshot.clone();
            embedded.nodes[index].native.bus_name = ":1.5".into();
            assert!(combo(&embedded).is_none());
        }
        snapshot.nodes[0].native.object_path = "/other_app".into();
        assert!(combo(&snapshot).is_none());
        snapshot.nodes[0].native.object_path = "/app".into();
        snapshot.nodes[4].name = Some("x".repeat(selection::MAX_OPTION + 1));
        assert!(combo(&snapshot).is_none());
        snapshot.nodes[4].name = Some("Second".into());
        snapshot.nodes[4].native = current;
        assert!(candidate(
            &snapshot,
            &children,
            1,
            snapshot.nodes[3].native.clone(),
            42
        )
        .is_none());
    }

    #[test]
    fn only_closed_single_select_noneditable_shapes_qualify() {
        let normal = [
            State::Visible,
            State::Showing,
            State::Enabled,
            State::Sensitive,
        ];
        let combo = normal.into_iter().collect();
        assert!(qualifies(Role::ComboBox, combo, 1));
        for state in [
            State::Indeterminate,
            State::Editable,
            State::Multiselectable,
            State::Expanded,
            State::Defunct,
            State::Stale,
            State::Transient,
        ] {
            let states = normal.into_iter().chain([state]).collect();
            assert!(!qualifies(Role::ComboBox, states, 1));
        }
        assert!(!qualifies(Role::ComboBox, combo, 2));
        let hidden = [State::Enabled, State::Sensitive].into_iter().collect();
        assert!(qualifies(Role::Menu, hidden, 2));
        assert!(!qualifies(Role::Menu, hidden, 0));
        assert!(!qualifies(Role::Menu, hidden, MAX_ROWS as i32 + 1));
        assert!(!qualifies(Role::Menu, combo, 2));
        let item = [State::Visible, State::Selectable].into_iter().collect();
        assert!(qualifies(Role::MenuItem, item, 0));
        assert!(!qualifies(Role::MenuItem, item, 1));
        assert!(!qualifies(Role::Separator, item, 0));
    }
}
