use super::*;

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn background_fill_preserves_changed_or_incomplete_plain_text_without_firing_events() {
    let _serial = serial();
    // Without a verified headless command line this attachment follows the
    // shared-desktop policy, even when the fixture runs without a display.
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let deadline = Instant::now() + Duration::from_secs(10);
    while page_value(
        &fixture,
        "document.readyState==='complete' && !!document.getElementById('save')",
    ) != true
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        page_value(
            &fixture,
            r#"
        document.body.innerHTML='<fieldset><input aria-label="Draft"></fieldset><textarea aria-label="Notes"></textarea><div role="textbox" aria-label="Rich" contenteditable="true">start</div>';
        window.group=document.querySelector('fieldset');
        window.draft=document.querySelector('input');
        window.notes=document.querySelector('textarea');
        window.rich=document.querySelector('[contenteditable]');
        window.events=[];
        for (const type of ['input','change']) document.addEventListener(type,e=>events.push(e.type));
        true
    "#,
        ),
        true
    );
    let fill = |target: Target, background: bool| {
        let mut request = Request::new(
            Some(session.id().into()),
            Operation::Act {
                target,
                action: Action::Fill {
                    value: "replacement".into(),
                },
                verify: None,
            },
        );
        if background {
            request.execution = Some(background::Execution::Background);
        }
        session.execute(&request)
    };
    let target = |name: &str| {
        let observed = observe(&session, &main);
        assert_eq!(observed["metadata"]["headless_input"], false);
        let nodes = observed["nodes"].as_array().unwrap();
        let field = nodes.iter().find(|n| n["name"] == name).unwrap_or_else(|| {
            panic!(
                "missing {name} in {:?}",
                nodes.iter().map(|n| &n["name"]).collect::<Vec<_>>()
            )
        });
        serde_json::from_value(field["target"].clone()).unwrap()
    };
    for (name, before, edit) in [
        ("Draft", "group.disabled=false", "group.disabled=true"),
        ("Draft", "group.disabled=true", "group.disabled=false"),
        ("Draft", "draft.value='first'", "draft.value='later'"),
        ("Draft", "draft.value=''", "draft.value='replacement'"),
        ("Notes", "notes.value='one'", "notes.value=''"),
        (
            "Notes",
            "notes.value='a'.repeat(4096)+'b'",
            "notes.value='a'.repeat(4096)+'c'",
        ),
        ("Draft", "draft.value='a'.repeat(4095)+'😀'", "true"),
    ] {
        page_value(&fixture, before);
        let original: Target = target(name);
        page_value(&fixture, edit);
        let state = "[draft.value,notes.value,events,document.activeElement.tagName]";
        let edited = page_value(&fixture, state);
        let result = fill(original.clone(), true);
        assert_eq!(result.commit_state, CommitState::NotCommitted);
        assert_eq!(result.effect, "not_applied");
        let error = result.error.unwrap();
        assert_eq!(error["code"], "CONTROL.FILL_CONFLICT");
        assert_eq!(error["details"]["dispatched"], false);
        assert_eq!(error["retryable"], false);
        for text in ["first", "later", "replacement", "😀", "sha256:"] {
            assert!(!error.to_string().contains(text));
        }
        assert!(fill(original, true).error.is_some());
        assert_eq!(page_value(&fixture, state), edited);
    }
    // An unrelated edit does not block the target. Empty and full-length
    // values are both comparable. The other replacement paths are unchanged.
    for (name, before, edit, property, background) in [
        (
            "Draft",
            "draft.value=''",
            "notes.value='other'",
            "draft.value",
            true,
        ),
        (
            "Notes",
            "notes.value='😀'.repeat(2048)",
            "true",
            "notes.value",
            true,
        ),
        (
            "Rich",
            "rich.textContent='a'",
            "rich.textContent='b'",
            "rich.textContent",
            true,
        ),
        (
            "Draft",
            "draft.value='a'",
            "draft.value='b'",
            "draft.value",
            false,
        ),
    ] {
        page_value(&fixture, &format!("events.length=0;{before}"));
        let prior = target(name);
        page_value(&fixture, edit);
        let result = fill(prior, background);
        assert!(result.error.is_none(), "{result:?}");
        assert_eq!(page_value(&fixture, property), "replacement");
        assert_eq!(page_value(&fixture, "events"), json!(["input", "change"]));
    }
}
