#![cfg(target_os = "linux")]
//! The AT-SPI provider against a private D-Bus that serves a small accessible
//! tree, including an occupied socket that lists no children but answers
//! GetChildAtIndex (as WebKitGTK does). Run under `dbus-run-session`:
//!
//! ```text
//! dbus-run-session -- cargo test -p aad-linux --test embedded_children_bus -- --ignored
//! ```

use aad_linux::atspi::native_provider;
use aad_runtime::{CancellationToken, Provider};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zbus::zvariant::OwnedObjectPath;

const SNAPSHOT: &str = "desktop.linux_atspi.snapshot@1";
const APPLICATIONS: &str = "desktop.linux_atspi.list_applications@1";
const NULL: &str = "/org/a11y/atspi/null";

/// One accessible object. Children are `(bus, path)`; an empty bus means the
/// serving connection itself.
#[derive(Clone, Default)]
struct Node {
    name: String,
    role: u32,
    child_count: i32,
    listed: Vec<(String, String)>,
    by_index: Vec<(String, String)>,
    index_delay: Duration,
    index_called: Option<Arc<AtomicBool>>,
    /// Answers nothing about itself, as a frozen application.
    stuck: bool,
}

struct Accessible {
    node: Node,
    own: String,
}

impl Accessible {
    fn reference(&self, (bus, path): &(String, String)) -> (String, OwnedObjectPath) {
        let bus = if bus.is_empty() { &self.own } else { bus };
        (
            bus.clone(),
            OwnedObjectPath::try_from(path.as_str()).unwrap(),
        )
    }
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Accessible {
    #[zbus(property)]
    async fn name(&self) -> String {
        if self.node.stuck {
            async_io::Timer::after(Duration::from_secs(30)).await;
        }
        self.node.name.clone()
    }
    #[zbus(property)]
    fn description(&self) -> String {
        String::new()
    }
    #[zbus(property)]
    fn locale(&self) -> String {
        "C".into()
    }
    #[zbus(property)]
    fn accessible_id(&self) -> String {
        String::new()
    }
    #[zbus(property)]
    fn child_count(&self) -> i32 {
        self.node.child_count
    }
    fn get_children(&self) -> Vec<(String, OwnedObjectPath)> {
        self.node
            .listed
            .iter()
            .map(|child| self.reference(child))
            .collect()
    }
    async fn get_child_at_index(&self, index: i32) -> (String, OwnedObjectPath) {
        if let Some(called) = &self.node.index_called {
            called.store(true, Ordering::SeqCst);
        }
        async_io::Timer::after(self.node.index_delay).await;
        self.reference(&self.node.by_index[index as usize])
    }
    fn get_role(&self) -> u32 {
        self.node.role
    }
    fn get_role_name(&self) -> String {
        String::new()
    }
    fn get_state(&self) -> Vec<u32> {
        vec![0, 0]
    }
    fn get_attributes(&self) -> HashMap<String, String> {
        HashMap::new()
    }
    fn get_interfaces(&self) -> Vec<String> {
        vec!["org.a11y.atspi.Accessible".into()]
    }
}

/// Serves `nodes` on a new connection, optionally under a well-known name.
fn serve(nodes: &[(&str, Node)], well_known: Option<&str>) -> zbus::blocking::Connection {
    let connection = zbus::blocking::Connection::session().unwrap();
    let own = connection.unique_name().unwrap().to_string();
    for (path, node) in nodes {
        connection
            .object_server()
            .at(
                *path,
                Accessible {
                    node: node.clone(),
                    own: own.clone(),
                },
            )
            .unwrap();
    }
    if let Some(name) = well_known {
        connection.request_name(name).unwrap();
    }
    connection
}

struct A11yBus {
    address: String,
}

#[zbus::interface(name = "org.a11y.Bus")]
impl A11yBus {
    fn get_address(&self) -> String {
        self.address.clone()
    }
}

fn snapshot(
    provider: &aad_linux::atspi::AtspiProvider,
    name: &str,
    max_depth: u32,
) -> Result<Value, aad_core::AutomationError> {
    provider.invoke(
        SNAPSHOT,
        json!({"application": {"name": name}, "max_depth": max_depth, "max_nodes": 50}),
        Some(Duration::from_secs(10)),
    )
}

fn paths(snapshot: &Value) -> Vec<(String, String)> {
    snapshot["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            let at = &node["provenance"];
            (
                at["bus_name"].as_str().unwrap().to_string(),
                at["object_path"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
#[ignore = "run under dbus-run-session; serves AT-SPI objects on a private D-Bus"]
fn embedded_children_are_read_by_index_within_the_deadline_and_cancellation() {
    std::env::remove_var("DISPLAY");
    std::env::remove_var("WAYLAND_DISPLAY");
    // The session bus doubles as the accessibility bus.
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .expect("run under dbus-run-session")
        .split(',')
        .next()
        .unwrap()
        .to_string();
    let session = zbus::blocking::Connection::session().unwrap();
    session
        .object_server()
        .at("/org/a11y/bus", A11yBus { address })
        .unwrap();
    session.request_name("org.a11y.Bus").unwrap();

    let frame = atspi::Role::Frame as u32;
    let web = Node {
        name: "Web page".into(),
        role: atspi::Role::DocumentWeb as u32,
        ..Node::default()
    };
    // The web process owns a well-known name, as a sandboxed WebKit one does.
    let web_process = serve(&[("/web", web)], Some("org.example.WebProcess"));
    let web_unique = web_process.unique_name().unwrap().to_string();
    let socket = |name: &str, delay: Duration, called: Option<Arc<AtomicBool>>| Node {
        name: name.into(),
        role: frame,
        child_count: 1,
        by_index: vec![("org.example.WebProcess".into(), "/web".into())],
        index_delay: delay,
        index_called: called,
        ..Node::default()
    };
    let embedded = serve(&[("/app", socket("Embedded", Duration::ZERO, None))], None);
    let stalled_timeout = Arc::new(AtomicBool::new(false));
    let stalled = serve(
        &[(
            "/app",
            socket(
                "Stalled",
                Duration::from_secs(10),
                Some(stalled_timeout.clone()),
            ),
        )],
        None,
    );
    let stalled_cancel = Arc::new(AtomicBool::new(false));
    let cancelled = serve(
        &[(
            "/app",
            socket(
                "Cancelled",
                Duration::from_secs(10),
                Some(stalled_cancel.clone()),
            ),
        )],
        None,
    );
    // A Qt-style separator: the only listed child is the null object.
    let separator = serve(
        &[
            (
                "/app",
                Node {
                    name: "Separator".into(),
                    role: frame,
                    child_count: 1,
                    listed: vec![(String::new(), "/menu".into())],
                    ..Node::default()
                },
            ),
            (
                "/menu",
                Node {
                    name: "Menu".into(),
                    role: atspi::Role::Menu as u32,
                    child_count: 1,
                    listed: vec![(String::new(), NULL.into())],
                    ..Node::default()
                },
            ),
        ],
        None,
    );
    let applications = [&embedded, &stalled, &cancelled, &separator]
        .map(|app| (app.unique_name().unwrap().to_string(), "/app".to_string()));
    let registry = Node {
        child_count: applications.len() as i32,
        listed: applications.to_vec(),
        ..Node::default()
    };
    let registry_bus = serve(
        &[("/org/a11y/atspi/accessible/root", registry)],
        Some("org.a11y.atspi.Registry"),
    );

    let provider = native_provider().unwrap();

    // The socket's child is read by index and named by its unique bus name.
    let full = snapshot(&provider, "Embedded", 8).unwrap();
    assert_eq!(full["truncated"], false, "{full:#}");
    assert_eq!(
        paths(&full)[1],
        (web_unique.clone(), "/web".to_string()),
        "{full:#}"
    );
    // At the depth limit the unlisted child is still a hidden one.
    let shallow = snapshot(&provider, "Embedded", 0).unwrap();
    assert_eq!(shallow["truncated"], true, "{shallow:#}");
    assert_eq!(shallow["truncation_reasons"][0]["code"], "max_depth");
    // A null placeholder that accounts for ChildCount hides nothing.
    let separated = snapshot(&provider, "Separator", 1).unwrap();
    assert_eq!(separated["truncated"], false, "{separated:#}");
    assert_eq!(paths(&separated).len(), 2);

    // A stalled GetChildAtIndex ends at the request deadline, well before
    // the reply (10 s) and the connection's method timeout (3 s).
    let started = Instant::now();
    let error = provider
        .invoke(
            SNAPSHOT,
            json!({"application": {"name": "Stalled"}, "max_nodes": 50}),
            Some(Duration::from_millis(1500)),
        )
        .unwrap_err();
    let elapsed = started.elapsed();
    eprintln!("stalled read: {} after {elapsed:?}", error.code);
    assert!(
        stalled_timeout.load(Ordering::SeqCst),
        "the read was reached"
    );
    assert_eq!(error.code, "DRIVER.TIMEOUT", "{error:?}");
    assert_eq!(error.effect, "not_applied");
    assert!(elapsed < Duration::from_millis(2000), "{elapsed:?}");

    // Cancellation during the same stalled read ends it promptly.
    let token = CancellationToken::new();
    let canceller = {
        let token = token.clone();
        let called = stalled_cancel.clone();
        std::thread::spawn(move || {
            while !called.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            token.cancel();
            Instant::now()
        })
    };
    let error = provider
        .invoke_cancellable(
            SNAPSHOT,
            json!({"application": {"name": "Cancelled"}, "max_nodes": 50}),
            Some(Duration::from_secs(20)),
            &token,
        )
        .unwrap_err();
    let returned = Instant::now();
    let cancelled_at = canceller.join().unwrap();
    eprintln!(
        "cancelled read: {} {:?} after cancel",
        error.code,
        returned.duration_since(cancelled_at)
    );
    assert_eq!(error.code, "DRIVER.CANCELLED", "{error:?}");
    assert_eq!(error.effect, "not_applied");
    assert!(
        returned.duration_since(cancelled_at) < Duration::from_millis(500),
        "{:?}",
        returned.duration_since(cancelled_at)
    );

    // One application stops answering. The others stay as quick to reach.
    let stuck = serve(
        &[(
            "/app",
            Node {
                name: "Stuck".into(),
                role: frame,
                stuck: true,
                ..Node::default()
            },
        )],
        None,
    );
    let bus = |of: &zbus::blocking::Connection| of.unique_name().unwrap().to_string();
    let listed = [
        vec![(bus(&stuck), "/app".to_string())],
        applications.to_vec(),
    ]
    .concat();
    let root = "/org/a11y/atspi/accessible/root";
    let server = registry_bus.object_server();
    assert!(server.remove::<Accessible, _>(root).unwrap());
    let node = Node {
        child_count: listed.len() as i32,
        listed: listed.clone(),
        ..Node::default()
    };
    let own = bus(&registry_bus);
    server.at(root, Accessible { node, own }).unwrap();
    let read = |operation: &str, input: Value, timeout: u64| {
        let started = Instant::now();
        let result = provider.invoke(operation, input, Some(Duration::from_millis(timeout)));
        (result, started.elapsed())
    };
    let of = |selector: Value| json!({"application": selector, "max_nodes": 50});

    // The list is complete, and tells which one did not say its name.
    for (timeout, limit) in [(10_000, 4_000), (1_000, 1_000)] {
        let (list, took) = read(APPLICATIONS, json!({}), timeout);
        let list = list.unwrap();
        eprintln!("list with {timeout} ms: {took:?}");
        let list = list["applications"].as_array().unwrap();
        assert_eq!(list.len(), listed.len(), "{list:#?}");
        assert_eq!(list[0]["bus_name"], bus(&stuck));
        assert_eq!(list[0]["name"], Value::Null);
        assert!(list[0]["process_id"].is_u64());
        assert_eq!(list[0]["application_responding"], false);
        assert_eq!(list[0]["cause"], "timed out");
        assert!(list[0]["hint"]
            .as_str()
            .unwrap()
            .contains("same application"));
        assert_eq!(list[1]["name"], "Embedded");
        for key in ["application_responding", "cause", "hint"] {
            assert!(list[1].get(key).is_none(), "{key} on a healthy application");
        }
        assert!(took < Duration::from_millis(limit), "{took:?}");
    }
    let (healthy, took) = read(SNAPSHOT, of(json!({"bus_name": bus(&embedded)})), 10_000);
    assert_eq!(paths(&healthy.unwrap()).len(), 2);
    assert!(took < Duration::from_secs(1), "{took:?}");
    // Asked for by a name it did not answer to, it may still be the one meant.
    for selector in [
        json!({"bus_name": bus(&stuck)}),
        json!({"name": "Embedded"}),
    ] {
        let (refused, took) = read(SNAPSHOT, of(selector), 10_000);
        let refused = refused.unwrap_err();
        assert_eq!(
            refused.details["application_responding"], false,
            "{refused:?}"
        );
        assert_eq!(refused.details["bus_name"], bus(&stuck));
        assert_eq!(refused.details["cause"], "timed out");
        assert!(refused.details["process_id"].is_u64());
        assert!(refused.details["hint"]
            .as_str()
            .unwrap()
            .contains("same application"));
        assert!(took < Duration::from_secs(4), "{took:?}");
    }
}
