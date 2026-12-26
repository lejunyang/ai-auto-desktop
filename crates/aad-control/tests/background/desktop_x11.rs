//! GTK 3 and Qt 5 windows behind the person. Needs an AT-SPI session bus.
use super::*;

const GTK: &str = r#"
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk
window = Gtk.Window(title='aad-behind-gtk')
window.move(300, 60)
rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(rows)
status = Gtk.Label(label='log')
def add(widget, name):
    widget.get_accessible().set_name(name)
    rows.pack_start(widget, False, False, 0)
def note(*_, what): status.set_text(status.get_text() + ' ' + what)
entry = Gtk.Entry(); add(entry, 'Name')
save = Gtk.Button(label='Save'); add(save, 'Save')
save.connect('clicked', lambda *_: note(what='saved'))
wrap = Gtk.CheckButton(label='Wrap'); add(wrap, 'Wrap')
wrap.connect('toggled', lambda box: note(what='wrap on' if box.get_active() else 'wrap off'))
size = Gtk.ComboBoxText(); size.append_text('Small'); size.append_text('Large'); add(size, 'Size')
size.set_active(0)
size.connect('changed', lambda box: note(what='size ' + box.get_active_text()))
size.connect('notify::popup-shown', lambda box, _: note(what='opened') if box.props.popup_shown else None)
rows.pack_start(status, False, False, 0)
window.show_all()
Gtk.main()
"#;

struct Program(Child);
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// A Qt process using the GTK theme can register a second, empty GTK tree
// before its Qt controls appear. Registry order does not identify the fixture.
fn fixture<'a>(programs: &'a [Value], process: u32, toolkit: &str) -> Option<&'a Value> {
    let mut matches = programs.iter().filter(|program| {
        let metadata = &program["metadata"];
        metadata["process_id"] == process && metadata["toolkit_name"] == toolkit
    });
    let only = matches.next()?;
    matches.next().is_none().then_some(only)
}

fn observe(session: &Session, process: u32, toolkit: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = call(session, Operation::Targets { provider: None }, None)
            .data
            .unwrap();
        let programs = listed["resources"].as_array().unwrap();
        if let Some(program) = fixture(programs, process, toolkit) {
            let observed = call(
                session,
                Operation::Observe {
                    resource_id: program["resource_id"].as_str().unwrap().into(),
                    max_nodes: 200,
                    view: Default::default(),
                },
                None,
            );
            if let Some(observed) = observed.data {
                return observed;
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected one {toolkit} tree for PID {process}: {listed} {:?}",
            session.unavailable()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The names and values of everything there.
fn shown(observed: &Value) -> String {
    let nodes = observed["nodes"].as_array().unwrap();
    let texts = nodes
        .iter()
        .map(|node| format!("{}={}", node["name"], node["value"]));
    texts.collect::<Vec<_>>().join(" ")
}

fn behind(mut program: Command, toolkit: &str, cases: Vec<(&str, Value, Then)>) {
    let program = Program(
        program
            .env("NO_AT_BRIDGE", "0")
            .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
            .spawn()
            .unwrap(),
    );
    let session = Session::native(Policy {
        allow_input: true,
        ..Default::default()
    });
    let snapshot = || observe(&session, program.0.id(), toolkit);
    snapshot();
    let person = Person::sit_down((0, 0, 200, 200));
    for (name, action, then) in cases {
        let observed = snapshot();
        let found = observed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["name"] == name)
            .unwrap_or_else(|| panic!("{name} not in {observed}"));
        let target = serde_json::from_value(found["target"].clone()).unwrap();
        let before = shown(&observed);
        let select = action["type"] == "select";
        beside(
            &person,
            &session,
            target,
            (name, action, then),
            || match shown(&snapshot()) {
                now if now == before => String::new(),
                now => now,
            },
            || 0,
        );
        if select {
            let after = snapshot();
            let log = after["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|node| node["name"].as_str())
                .find(|name| name.starts_with("log "))
                .unwrap();
            assert_eq!(log.matches("size Large").count(), 1, "{log}");
            assert!(!log.contains("opened"), "{log}");
        }
    }
}

#[test]
fn fixture_requires_one_registration_from_the_expected_process_and_toolkit() {
    let gtk = json!({"metadata":{"process_id":7,"toolkit_name":"gtk"}});
    let qt = json!({"metadata":{"process_id":7,"toolkit_name":"Qt"}});
    let other = json!({"metadata":{"process_id":8,"toolkit_name":"Qt"}});
    let mut programs = vec![gtk.clone(), other];
    assert!(fixture(&programs, 7, "Qt").is_none());
    programs.push(qt.clone());
    assert_eq!(fixture(&programs, 7, "Qt"), Some(&qt));
    programs.reverse();
    assert_eq!(fixture(&programs, 7, "gtk"), Some(&gtk));
    programs.push(qt);
    assert!(fixture(&programs, 7, "Qt").is_none());
}

#[test]
#[ignore = "types on the desktop it runs on; needs GTK 3 for Python"]
fn gtk_controls_are_operated_beside_a_typing_person() {
    use Then::{Refuses, Shows};
    let mut program = Command::new("python3");
    program.args(["-c", GTK]);
    behind(
        program,
        "gtk",
        vec![
            (
                "Name",
                json!({"type": "fill", "value": "filled"}),
                Shows("filled"),
            ),
            (
                "Name",
                json!({"type": "focus"}),
                Refuses("requires_foreground"),
            ),
            ("Save", json!({"type": "invoke"}), Shows("saved")),
            (
                "Wrap",
                json!({"type":"check","checked":true}),
                Shows("wrap on"),
            ),
            (
                "Wrap",
                json!({"type":"check","checked":false}),
                Shows("wrap off"),
            ),
            (
                "Size",
                json!({"type":"select","option":"Large"}),
                Shows("size Large"),
            ),
            (
                "Size",
                json!({"type":"select","option":"Large"}),
                Then::Works,
            ),
            // Its open list takes the keys the person types elsewhere.
            (
                "Size",
                json!({"type": "invoke"}),
                Refuses("unverified_action"),
            ),
        ],
    );
}

#[test]
#[ignore = "types on the desktop it runs on; needs AAD_TEST_QT, tests/linux/qt_atspi_fixture.cpp built"]
fn qt_controls_are_operated_beside_a_typing_person() {
    use Then::{Refuses, Shows};
    let program = std::env::var_os("AAD_TEST_QT").expect("set AAD_TEST_QT");
    let entry = "Qt fixture text entry";
    let button = "Invoke Qt fixture button";
    behind(
        Command::new(program),
        "Qt",
        vec![
            (
                entry,
                json!({"type": "fill", "value": "filled"}),
                Shows("filled"),
            ),
            (
                entry,
                json!({"type": "focus"}),
                Refuses("requires_foreground"),
            ),
            (
                button,
                json!({"type": "invoke"}),
                Shows("Qt fixture status invoked"),
            ),
            (
                "Wrap",
                json!({"type":"check","checked":true}),
                Shows("wrap on"),
            ),
            (
                "Wrap",
                json!({"type":"check","checked":false}),
                Shows("wrap off"),
            ),
        ],
    );
}

#[test]
#[ignore = "needs GTK 3 and an isolated X11 desktop"]
fn gtk_combo_reverted_by_the_application_is_uncertain_and_never_retried() {
    let fixture = r#"
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, GLib
window = Gtk.Window(title='aad-revert-gtk')
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
combo = Gtk.ComboBoxText()
combo.get_accessible().set_name('Size')
combo.append_text('Small')
combo.append_text('Large')
combo.set_active(0)
log = Gtk.Label(label='changes')
def record(widget):
    log.set_text(log.get_text() + ' ' + widget.get_active_text())
    if widget.get_active() == 1:
        GLib.timeout_add(40, lambda: widget.set_active(0))
combo.connect('changed', record)
box.add(combo)
box.add(log)
window.show_all()
Gtk.main()
"#;
    let program = Program(
        Command::new("python3")
            .env("NO_AT_BRIDGE", "0")
            .args(["-c", fixture])
            .spawn()
            .unwrap(),
    );
    let session = Session::native(Policy {
        allow_input: true,
        ..Default::default()
    });
    let observed = observe(&session, program.0.id(), "gtk");
    let size = observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "Size")
        .unwrap();
    assert_eq!(size["options"], json!(["Small", "Large"]));
    let operation = Operation::Act {
        target: serde_json::from_value(size["target"].clone()).unwrap(),
        action: Action::Select {
            option: "Large".into(),
        },
        verify: None,
    };
    let response = call(&session, operation, Some(Execution::Background));
    assert_eq!(response.effect, "unknown", "{response:?}");
    let error = response.error.unwrap();
    assert_eq!(error["retryable"], false);
    assert_eq!(error["details"]["dispatch_started"], true);
    let after = observe(&session, program.0.id(), "gtk");
    assert!(
        after["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["name"] == "changes Large Small"),
        "{after}"
    );
}
