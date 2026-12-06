use super::*;
use aad_control::browser_access::BrowserAccess;

fn granted_session(fixture: &Fixture, access: BrowserAccess) -> Session {
    Session::new(
        vec![Arc::new(BrowserBackend::with_access(
            fixture.port,
            access.clone(),
        ))],
        Policy {
            allow_input: true,
            browser_access: access,
            ..Default::default()
        },
    )
}

fn wait_for_url(fixture: &Fixture, url: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if page_value(fixture, "location.href") == url
            && page_value(fixture, "document.readyState") == "complete"
        {
            return;
        }
        assert!(Instant::now() < deadline, "did not reach {url}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "real sandboxed Chromium"]
fn network_withholds_a_live_frame_after_its_document_leaves_the_grant() {
    let _serial = serial();
    let fixture = Fixture::new();
    let granted = fixture.root.join("granted");
    std::fs::create_dir(&granted).unwrap();
    let parent = granted.join("parent.html");
    let child = granted.join("child.html");
    let restored = granted.join("restored.html");
    let denied = fixture.root.join("denied.html");
    std::fs::write(&parent, "<iframe src='child.html'></iframe>").unwrap();
    std::fs::write(&child, "<p>granted</p>").unwrap();
    std::fs::write(
        granted.join("probe.svg"),
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#,
    )
    .unwrap();
    let probe = granted.join("restored.js");
    std::fs::write(&probe, "document.body.dataset.restored = 'yes'").unwrap();
    std::fs::write(&restored, "<body><script src='restored.js'></script>").unwrap();
    std::fs::write(&denied, "<p>denied</p>").unwrap();
    let url = |path: &std::path::Path| url::Url::from_file_path(path).unwrap().to_string();
    let recovery_probe = url(&probe);
    let mut cdp = fixture.client();
    cdp.command("Page.navigate", json!({"url":url(&parent)}))
        .unwrap();
    wait_for_url(&fixture, &url(&parent));
    let session = granted_session(&fixture, BrowserAccess::new(&[granted], &[]).unwrap());
    let main = main_of(&session, &fixture.page_id);
    let frame = frame_of(&session, |meta| meta["url"] == url(&child));
    let id = frame["metadata"]["frame_id"].as_str().unwrap();
    let resource = frame["resource_id"].as_str().unwrap();
    let script = "new Promise(resolve => {
        const image = new Image();
        image.onload = () => resolve(true);
        image.onerror = () => resolve(false);
        image.src = 'probe.svg?scope=grant';
        document.body.append(image);
    })";
    let world = cdp
        .command("Page.createIsolatedWorld", json!({"frameId":id}))
        .unwrap();
    let result = cdp
        .command(
            "Runtime.evaluate",
            json!({"expression":script,"contextId":world["executionContextId"],"awaitPromise":true}),
        )
        .unwrap();
    assert_eq!(result["result"]["value"], true, "{result}");
    let timeout = Duration::from_secs(5);
    let before = session
        .browser_network(resource, 50, false, timeout)
        .unwrap();
    assert!(
        before["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| { r["frame_id"] == id && r["url"].as_str().unwrap().contains("scope=grant") }),
        "{before}"
    );

    cdp.command("Page.enable", json!({})).unwrap();
    cdp.command("Network.enable", json!({})).unwrap();
    cdp.drain_events();
    let fragment = "#before-frame-request";
    cdp.command(
        "Runtime.evaluate",
        json!({"expression":format!("history.replaceState(null, '', {fragment:?})")}),
    )
    .unwrap();
    let fragment_probe = "scope=after-fragment";
    let result = cdp
        .command(
            "Runtime.evaluate",
            json!({"expression":script.replace("scope=grant", fragment_probe),
                "contextId":world["executionContextId"],"awaitPromise":true}),
        )
        .unwrap();
    assert_eq!(result["result"]["value"], true, "{result}");
    let mut events = Vec::new();
    let probe_url = url(&parent.with_file_name("probe.svg")) + "?" + fragment_probe;
    let sent = wait_for_completed_request(&mut cdp, &mut events, timeout, &probe_url);
    assert_eq!(sent["frameId"], id, "{sent}");
    let fragment_url = url(&parent) + fragment;
    assert!(
        events
            .iter()
            .take_while(|event| {
                event["method"] != "Network.requestWillBeSent"
                    || event["params"]["requestId"] != sent["requestId"]
            })
            .any(|event| {
                event["method"] == "Page.navigatedWithinDocument"
                    && event["params"]["frameId"] == fixture.page_id
                    && event["params"]["url"] == fragment_url
            }),
        "the same-document navigation must precede the iframe request: {events:?}"
    );
    // No aad call refreshed the frame tree between the fragment change and the request.
    for (resource, scope) in [(main.as_str(), "page"), (resource, "frame")] {
        let network = session
            .browser_network(resource, 50, false, timeout)
            .unwrap();
        assert_eq!(network["scope"], scope);
        assert_eq!(network["frame_access_checked"], true);
        assert_eq!(
            network["timeline"]["generation"],
            before["timeline"]["generation"]
        );
        assert!(
            network["requests"].as_array().unwrap().iter().any(|row| {
                row["request_id"] == sent["requestId"]
                    && row["frame_id"] == id
                    && row["url"] == sent["request"]["url"]
                    && row["state"] == "finished"
            }),
            "{network}"
        );
    }

    let main_probe = cdp.command(
        "Runtime.evaluate",
        json!({"expression":script.replace("scope=grant", "scope=main-granted"), "awaitPromise":true}),
    ).unwrap();
    assert_eq!(main_probe["result"]["value"], true, "{main_probe}");
    let wait_for_prompt = |cdp: &mut aad_browser::cdp::Client| {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            events.extend(cdp.drain_events().events);
            if events
                .iter()
                .any(|e| e["method"] == "Page.javascriptDialogOpening")
            {
                return events;
            }
            assert!(
                Instant::now() < deadline,
                "the fixture did not open its prompt"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let dismiss_prompt = || {
        let dialog = find(
            &session,
            &observe(&session, &main),
            "alertdialog",
            "Your name?",
        );
        let dismissed = act(&session, dialog, Action::Dismiss {});
        assert!(dismissed.error.is_none(), "{dismissed:?}");
    };

    // The main document keeps its identity and access across a fragment change.
    cdp.command(
        "Runtime.evaluate",
        json!({"expression":r#"
        setTimeout(() => {
            history.replaceState(null, '', '#still-granted');
            prompt('Your name?');
        }, 0)
    "#}),
    )
    .unwrap();
    let events = wait_for_prompt(&mut cdp);
    assert!(
        events.iter().any(|event| {
            event["method"] == "Page.navigatedWithinDocument"
                && event["params"]["frameId"] == fixture.page_id
                && event["params"]["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("#still-granted"))
        }),
        "{events:?}"
    );
    let same_document = session.browser_network(&main, 50, false, timeout).unwrap();
    assert_eq!(same_document["frame_access_checked"], false);
    assert!(
        same_document["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| {
                row["frame_id"] == id && row["url"].as_str().unwrap().ends_with("scope=grant")
            }),
        "{same_document}"
    );
    assert_eq!(
        same_document["withheld_by_grant"],
        before["withheld_by_grant"]
    );
    dismiss_prompt();
    cdp.drain_events();

    let denied_url = json!(url(&denied));
    // The page navigates its iframe and opens the dialog on load, without any
    // aad observation or input between the two browser events.
    cdp.command(
        "Runtime.evaluate",
        json!({"expression":format!(r#"
        setTimeout(() => {{
            const frame = document.querySelector('iframe');
            frame.onload = () => {{
                frame.onload = null;
                prompt('Your name?');
            }};
            frame.src = {denied_url};
        }}, 0)
    "#)}),
    )
    .unwrap();
    let events = wait_for_prompt(&mut cdp);
    assert!(
        events.iter().any(|event| {
            event["method"] == "Page.frameNavigated"
                && event["params"]["frame"]["id"] == id
                && event["params"]["frame"]["url"] == denied_url
        }),
        "the prompt must follow the denied navigation: {events:?}"
    );
    let during_dialog = session.browser_network(&main, 50, false, timeout).unwrap();
    assert_eq!(during_dialog["scope"], "page");
    assert_eq!(during_dialog["frame_access_checked"], false);
    assert_eq!(
        during_dialog["timeline"]["generation"],
        before["timeline"]["generation"]
    );
    assert!(
        during_dialog["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["frame_id"] != id),
        "{during_dialog}"
    );
    assert!(
        during_dialog["withheld_by_grant"].as_u64().unwrap() >= 1,
        "{during_dialog}"
    );
    assert!(
        during_dialog["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| { r["url"].as_str().unwrap().ends_with("scope=main-granted") }),
        "{during_dialog}"
    );
    dismiss_prompt();

    // Resolve the same enumerated resource against the live document each time.
    let blocked = frame_of(&session, |meta| meta["url"] == url(&denied));
    assert_eq!(blocked["resource_id"], resource);
    assert_eq!(blocked["metadata"]["access_error"]["code"], "POLICY.DENIED");
    assert_eq!(
        session
            .browser_network(resource, 50, false, timeout)
            .unwrap_err()
            .code,
        "POLICY.DENIED"
    );
    let after = session.browser_network(&main, 50, false, timeout).unwrap();
    assert_eq!(after["scope"], "page");
    assert_eq!(
        after["timeline"]["generation"],
        before["timeline"]["generation"]
    );
    assert!(after["withheld_by_grant"].as_u64().unwrap() >= 1, "{after}");
    assert!(
        after["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["frame_id"] != id),
        "{after}"
    );

    cdp.drain_events();
    let restored_url = url(&restored);
    let navigation = cdp
        .command("Page.navigate", json!({"frameId":id, "url":restored_url}))
        .unwrap();
    let sent = wait_for_completed_request(&mut cdp, &mut Vec::new(), timeout, &recovery_probe);
    assert_eq!(sent["frameId"], id, "{sent}");
    assert_eq!(sent["loaderId"], navigation["loaderId"], "{sent}");
    // The network request is the first aad call after the granted document
    // loads, and collection stayed on in the shared renderer.
    for (resource, scope) in [(resource, "frame"), (main.as_str(), "page")] {
        let recovery = session
            .browser_network(resource, 50, false, timeout)
            .unwrap();
        assert_eq!(recovery["scope"], scope);
        assert_eq!(
            recovery["timeline"]["generation"],
            before["timeline"]["generation"]
        );
        let rows = recovery["requests"].as_array().unwrap();
        assert!(
            rows.iter().any(|row| {
                row["url"] == recovery_probe
                    && row["frame_id"] == id
                    && row["request_id"] == sent["requestId"]
                    && row["status"] == 200
            }),
            "{recovery}"
        );
        assert!(
            rows.iter().any(|row| {
                row["url"] == restored_url
                    && row["frame_id"] == id
                    && row["resource_type"] == "Document"
            }),
            "{recovery}"
        );
        assert!(
            rows.iter().all(|row| row["url"] != denied_url),
            "{recovery}"
        );
    }
}

fn wait_for_completed_request(
    cdp: &mut aad_browser::cdp::Client,
    events: &mut Vec<Value>,
    timeout: Duration,
    url: &str,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        events.extend(cdp.drain_events().events);
        if let Some(sent) = events.iter().find(|event| {
            event["method"] == "Network.requestWillBeSent"
                && event["params"]["request"]["url"] == url
        }) {
            if events.iter().any(|event| {
                event["method"] == "Network.loadingFinished"
                    && event["params"]["requestId"] == sent["params"]["requestId"]
            }) {
                return sent["params"].clone();
            }
        }
        assert!(
            Instant::now() < deadline,
            "the fixture request did not finish: {events:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "real sandboxed Chromium"]
fn file_document_grants_cover_navigation_actual_click_and_fresh_access_checks() {
    let _serial = serial();
    let fixture = Fixture::with_automation(true);
    let dir = fixture.root.join("granted documents");
    std::fs::create_dir(&dir).unwrap();
    let inside = dir.join("测试 page.html");
    let outside = fixture.root.join("outside.html");
    std::fs::write(&inside, "<!doctype html><title>AAD local file</title><button onclick=\"document.body.dataset.clicked='yes'\">Local fixture button</button>").unwrap();
    std::fs::write(
        &outside,
        "<!doctype html><title>Outside fixture</title><p>Must not be observed without a grant</p>",
    )
    .unwrap();
    let url = url::Url::from_file_path(&inside).unwrap().to_string();
    let outside_url = url::Url::from_file_path(&outside).unwrap().to_string();
    let (default, _) = session_for(&fixture);
    let main = main_of(&default, &fixture.page_id);
    let observed = observe(&default, &main);
    assert_eq!(
        act(
            &default,
            document(&default, &observed),
            Action::Navigate { url: url.clone() }
        )
        .error
        .unwrap()["code"],
        "POLICY.DENIED"
    );
    default.close();

    let session = granted_session(&fixture, BrowserAccess::new(&[dir], &[]).unwrap());
    let main = main_of(&session, &fixture.page_id);
    let observed = observe(&session, &main);
    let navigated = act(
        &session,
        document(&session, &observed),
        Action::Navigate { url: url.clone() },
    );
    assert!(navigated.error.is_none(), "{navigated:?}");
    wait_for_url(&fixture, &url);
    let observed = observe(&session, &main);
    let clicked = act(
        &session,
        find(&session, &observed, "button", "Local fixture button"),
        Action::click(),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(page_value(&fixture, "document.body.dataset.clicked"), "yes");

    let observed = observe(&session, &main);
    let denied = act(
        &session,
        document(&session, &observed),
        Action::OpenTab {
            url: outside_url.clone(),
        },
    );
    assert_eq!(denied.error.unwrap()["code"], "POLICY.DENIED");
    let observed = observe(&session, &main);
    let old_button = find(&session, &observed, "button", "Local fixture button");
    // Independent verifier simulates a user/external navigation between calls.
    fixture
        .client()
        .command("Page.navigate", json!({"url":outside_url}))
        .unwrap();
    wait_for_url(&fixture, &outside_url);
    assert_eq!(
        act(&session, old_button, Action::click()).error.unwrap()["code"],
        "POLICY.DENIED"
    );
    let listed = targets(&session);
    let denied = listed
        .iter()
        .find(|r| r["metadata"]["page_id"] == fixture.page_id)
        .unwrap();
    assert!(denied["capabilities"].as_array().unwrap().is_empty());
    assert_eq!(denied["metadata"]["access_error"]["code"], "POLICY.DENIED");
    let refused = call(
        &session,
        Operation::Observe {
            resource_id: denied["resource_id"].as_str().unwrap().into(),
            max_nodes: 100,
            view: Default::default(),
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "POLICY.DENIED");
}

#[test]
#[ignore = "real sandboxed Chromium"]
fn internal_origin_grant_opens_actual_browser_ui_and_refuses_other_origins() {
    let _serial = serial();
    let fixture = Fixture::with_automation(true);
    let session = granted_session(
        &fixture,
        BrowserAccess::new(
            &[],
            &["chrome://version".into(), "chrome://settings".into()],
        )
        .unwrap(),
    );
    let main = main_of(&session, &fixture.page_id);
    let observed = observe(&session, &main);
    let result = act(
        &session,
        document(&session, &observed),
        Action::Navigate {
            url: "chrome://version".into(),
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    wait_for_url(&fixture, "chrome://version/");
    let observed = observe(&session, &main);
    assert!(observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["name"]
            .as_str()
            .is_some_and(|name| name.contains("Chromium") || name.contains("Chrome"))));
    let result = act(
        &session,
        document(&session, &observed),
        Action::Navigate {
            url: "chrome://extensions".into(),
        },
    );
    assert_eq!(result.error.unwrap()["code"], "POLICY.DENIED");
    let observed = observe(&session, &main);
    let result = act(
        &session,
        document(&session, &observed),
        Action::Navigate {
            url: "chrome://settings".into(),
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    wait_for_url(&fixture, "chrome://settings/");
    // Narrow windows collapse Settings' search into a button. Exercise that
    // real UI transition before looking for its editable field.
    let observed = observe(&session, &main);
    if let Some(search) = observed["nodes"].as_array().unwrap().iter().find(|n| {
        n["role"] == "button" && matches!(n["name"].as_str(), Some("搜索设置" | "Search settings"))
    }) {
        let target = serde_json::from_value(search["target"].clone()).unwrap();
        let result = act(&session, target, Action::click());
        assert!(result.error.is_none(), "{result:?}");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let observed = loop {
        let response = call(
            &session,
            Operation::Observe {
                resource_id: main.clone(),
                max_nodes: 2000,
                view: Default::default(),
            },
        );
        assert!(response.error.is_none(), "{response:?}");
        let observed = response.data.unwrap();
        if observed["nodes"].as_array().unwrap().iter().any(|n| {
            matches!(n["role"].as_str(), Some("searchbox" | "textbox"))
                && n["actions"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|a| a == "fill"))
        }) {
            break observed;
        }
        assert!(
            Instant::now() < deadline,
            "settings search was not exposed after opening the search UI"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let search = observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| {
            matches!(n["role"].as_str(), Some("searchbox" | "textbox"))
                && n["actions"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|a| a == "fill"))
        })
        .unwrap();
    let target = serde_json::from_value(search["target"].clone()).unwrap();
    let result = act(
        &session,
        target,
        Action::Fill {
            value: "appearance".into(),
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(page_value(&fixture, "(()=>{const todo=[document];while(todo.length){const root=todo.pop();for(const el of root.querySelectorAll('*')){if(el.tagName==='INPUT'&&el.value==='appearance')return true;if(el.shadowRoot)todo.push(el.shadowRoot);}}return false;})()"), true);
    if let Some(directory) = std::env::var_os("AAD_BROWSER_ACCESS_ARTIFACTS") {
        use base64::Engine;
        let observed = observe(&session, &main);
        let captured = call(
            &session,
            Operation::Capture {
                target: document(&session, &observed),
            },
        );
        assert!(captured.error.is_none(), "{captured:?}");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(captured.data.unwrap()["data"].as_str().unwrap())
            .unwrap();
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("chromium-settings-search.png"), bytes).unwrap();
    }
}
