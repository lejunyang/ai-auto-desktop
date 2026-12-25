//! WinForms and WPF windows behind the person.
use super::*;

const WINFORMS: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$form = New-Object Windows.Forms.Form
$form.Text = 'aad-behind-winforms'; $form.Width = 520; $form.Height = 560
$form.StartPosition = 'Manual'; $form.Left = 420; $form.Top = 40
$log = New-Object Windows.Forms.Label; $log.Text = 'log'; $log.Name = 'log'; $log.Width = 480; $log.Top = 490
$top = 5
function Add($control, $name, $height) {
  $control.AccessibleName = $name; $control.Name = $name; $control.Left = 5; $control.Top = $script:top
  $control.Width = 460; $control.Height = $height; $script:top += $height + 8; $form.Controls.Add($control)
}
$name = New-Object Windows.Forms.TextBox; Add $name 'Name' 24
$name.Add_KeyDown({ $log.Text += ' key:' + $_.KeyCode })
$notes = New-Object Windows.Forms.TextBox; $notes.Multiline = $true; $notes.AcceptsReturn = $true
$notes.ScrollBars = 'Vertical'; $notes.Text = (1..60 | ForEach-Object { "line $_" }) -join "`r`n"; Add $notes 'Notes' 70
$rich = New-Object Windows.Forms.RichTextBox; Add $rich 'Rich' 50
$save = New-Object Windows.Forms.Button; $save.Text = 'Save'; Add $save 'Save' 26
$save.Add_Click({ $log.Text += ' save' })
$agree = New-Object Windows.Forms.CheckBox; $agree.Text = 'Agree'; Add $agree 'Agree' 24
$agree.Add_CheckedChanged({ $log.Text += ' agree:' + $agree.Checked })
$list = New-Object Windows.Forms.ListBox; 1..80 | ForEach-Object { [void]$list.Items.Add("Item $_") }; Add $list 'List' 100
$list.Add_SelectedIndexChanged({ $log.Text += ' list:' + $list.SelectedItem })
$size = New-Object Windows.Forms.ComboBox; [void]$size.Items.AddRange(@('Small', 'Large')); Add $size 'Size' 26
$form.Controls.Add($log)
[void]$form.ShowDialog()
"#;

const WPF: &str = r#"
Add-Type -AssemblyName PresentationFramework
$items = (1..80 | ForEach-Object { "<ListBoxItem Content='Item $_'/>" }) -join ''
[xml]$xaml = "<Window xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' xmlns:x='http://schemas.microsoft.com/winfx/2006/xaml'
 Title='aad-behind-wpf' Width='520' Height='520' Left='420' Top='40'><StackPanel>
 <TextBox x:Name='name' AutomationProperties.Name='Name'/>
 <TextBox x:Name='notes' AutomationProperties.Name='Notes' Height='70' AcceptsReturn='True' VerticalScrollBarVisibility='Visible'/>
 <Button x:Name='save' AutomationProperties.Name='Save'>Save</Button>
 <CheckBox x:Name='agree' AutomationProperties.Name='Agree'>Agree</CheckBox>
 <ListBox x:Name='list' AutomationProperties.Name='List' Height='100'>$items</ListBox>
 <ComboBox AutomationProperties.Name='Size'><ComboBoxItem>Small</ComboBoxItem><ComboBoxItem>Large</ComboBoxItem></ComboBox>
 <TextBlock x:Name='log' AutomationProperties.AutomationId='log'>log</TextBlock></StackPanel></Window>"
$window = [Windows.Markup.XamlReader]::Load((New-Object System.Xml.XmlNodeReader $xaml))
$get = { param($id) $window.FindName($id) }
$log = & $get 'log'
(& $get 'notes').Text = (1..60 | ForEach-Object { "line $_" }) -join "`r`n"
(& $get 'save').Add_Click({ $log.Text += ' save' })
(& $get 'agree').Add_Checked({ $log.Text += ' agree:True' })
(& $get 'agree').Add_Unchecked({ $log.Text += ' agree:False' })
(& $get 'list').Add_SelectionChanged({ $log.Text += ' list:' + (& $get 'list').SelectedItem.Content })
[void]$window.ShowDialog()
"#;

struct Host(Child);
impl Host {
    fn start(script: &str) -> Self {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-STA",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        // A script block, so that standard input is read to its end first.
        let script = format!("& {{\n{script}\n}}\n\n");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        Self(child)
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn observe(session: &Session, title: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = call(session, Operation::Targets { provider: None }, None)
            .data
            .unwrap();
        let windows = listed["resources"].as_array().unwrap();
        if let Some(window) = windows.iter().find(|window| {
            window["name"]
                .as_str()
                .is_some_and(|name| name.starts_with(title))
        }) {
            let observed = call(
                session,
                Operation::Observe {
                    resource_id: window["resource_id"].as_str().unwrap().into(),
                    max_nodes: 400,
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
            "{title} never appeared: {listed}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn node<'a>(observed: &'a Value, role: &str, name: &str) -> &'a Value {
    observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["name"] == name && (role.is_empty() || node["role"] == role))
        .unwrap_or(&Value::Null)
}

/// What the window shows: its log and the start of each text.
fn shown(observed: &Value) -> String {
    let log = observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["automation_id"] == "log")
        .map(|node| node["name"].as_str().unwrap_or_default().to_string());
    let value = |name| {
        let text = node(observed, "", name)["value"].as_str().unwrap_or("-");
        text.chars()
            .take(24)
            .collect::<String>()
            .replace("\r\n", "/")
    };
    format!(
        "{} name={} notes={} rich={}",
        log.unwrap_or_default(),
        value("Name"),
        value("Notes"),
        value("Rich")
    )
}

fn behind(title: &str, script: &str, cases: Vec<(&str, &str, Value, Then)>) {
    let person = Person::sit_down((0, 0, 300, 300));
    let _host = Host::start(script);
    operate(&person, title, cases, |session, before| {
        match shown(&observe(session, title)) {
            now if now == shown(before) => String::new(),
            now => now,
        }
    });
}

/// The window once nothing in it moves any more.
fn settled(session: &Session, title: &str) -> Value {
    let places = |observed: &Value| {
        let nodes = observed["nodes"].as_array().unwrap().iter();
        nodes
            .map(|node| format!("{}{}{}", node["role"], node["name"], node["bounds"]))
            .collect::<Vec<_>>()
    };
    let mut last = observe(session, title);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(250));
        let now = observe(session, title);
        if places(&now) == places(&last) {
            return now;
        }
        last = now;
    }
    last
}

/// `changed` tells what an action left, given what was there before it.
fn operate(
    person: &Person,
    title: &str,
    cases: Vec<(&str, &str, Value, Then)>,
    changed: impl Fn(&Session, &Value) -> String,
) {
    let session = Session::native(Policy {
        allow_input: true,
        ..Default::default()
    });
    for (role, name, action, then) in cases {
        let observed = settled(&session, title);
        let found = node(&observed, role, name);
        let target = serde_json::from_value(found["target"].clone())
            .unwrap_or_else(|_| panic!("{role} {name} not found"));
        beside(
            person,
            &session,
            target,
            (name, action, then),
            || changed(&session, &observed),
            || 0,
        );
    }
}

#[test]
#[ignore = "types on the desktop it runs on"]
fn classic_controls_are_operated_beside_a_typing_person() {
    use Then::{Refuses, Shows, Works};
    behind(
        "aad-behind-winforms",
        WINFORMS,
        vec![
            (
                "edit",
                "Name",
                json!({"type": "fill", "value": "filled"}),
                Shows("name=filled"),
            ),
            (
                "edit",
                "Name",
                json!({"type": "type_text", "text": "héy"}),
                Shows("name=héyfilled"),
            ),
            (
                "edit",
                "Name",
                json!({"type": "key", "keys": ["backspace"]}),
                Shows("name=héfilled"),
            ),
            (
                "edit",
                "Name",
                json!({"type": "key", "keys": ["ctrl", "a"]}),
                Refuses("shared_input"),
            ),
            (
                "",
                "Notes",
                json!({"type": "type_text", "text": "a\nb"}),
                Shows("notes=a/bline 1"),
            ),
            (
                "",
                "Notes",
                json!({"type": "scroll", "direction": "down"}),
                Works,
            ),
            (
                "",
                "Rich",
                json!({"type": "type_text", "text": "rich text"}),
                Shows("rich=rich text"),
            ),
            ("button", "Save", json!({"type": "invoke"}), Shows("save")),
            (
                "button",
                "Save",
                json!({"type": "click"}),
                Refuses("shared_input"),
            ),
            (
                "check_box",
                "Agree",
                json!({"type": "invoke"}),
                Shows("agree:True"),
            ),
            ("list_item", "Item 3", json!({"type": "invoke"}), Works),
            // From where the last one left the selection.
            (
                "list",
                "List",
                json!({"type": "key", "keys": ["down"]}),
                Shows("list:Item 4"),
            ),
            (
                "list",
                "List",
                json!({"type": "scroll", "direction": "down"}),
                Works,
            ),
            (
                "combo_box",
                "Size",
                json!({"type": "fill", "value": "Large"}),
                Refuses("unverified_action"),
            ),
            (
                "edit",
                "Name",
                json!({"type": "focus"}),
                Refuses("requires_foreground"),
            ),
        ],
    );
}

#[test]
#[ignore = "types on the desktop it runs on"]
fn wpf_controls_are_operated_beside_a_typing_person() {
    use Then::{Refuses, Shows, Works};
    behind(
        "aad-behind-wpf",
        WPF,
        vec![
            (
                "edit",
                "Name",
                json!({"type": "fill", "value": "filled"}),
                Shows("name=filled"),
            ),
            // Drawn by the program itself: no window of its own to send to.
            (
                "edit",
                "Name",
                json!({"type": "type_text", "text": "hey"}),
                Refuses("shared_input"),
            ),
            (
                "list",
                "List",
                json!({"type": "key", "keys": ["down"]}),
                Refuses("shared_input"),
            ),
            (
                "",
                "Notes",
                json!({"type": "scroll", "direction": "down"}),
                Works,
            ),
            ("button", "Save", json!({"type": "invoke"}), Shows("save")),
            (
                "button",
                "Save",
                json!({"type": "click"}),
                Refuses("shared_input"),
            ),
            (
                "check_box",
                "Agree",
                json!({"type": "invoke"}),
                Shows("agree:True"),
            ),
            (
                "list_item",
                "Item 3",
                json!({"type": "invoke"}),
                Shows("list:Item 3"),
            ),
            (
                "list",
                "List",
                json!({"type": "scroll", "direction": "down"}),
                Works,
            ),
            (
                "edit",
                "Name",
                json!({"type": "focus"}),
                Refuses("requires_foreground"),
            ),
        ],
    );
}

/// Many desktop programs are Chromium inside. Without a debugging port their
/// pages are reached the way other windows are.
fn chromium(person: Person) {
    use Then::{Refuses, Shows};
    let browser = Browser::start_with(&["--force-renderer-accessibility"]);
    operate(
        &person,
        "Fixture",
        vec![
            (
                "button",
                "Save",
                json!({"type": "invoke"}),
                Shows("save:true"),
            ),
            (
                "edit",
                "Name",
                json!({"type": "fill", "value": "filled"}),
                Shows("input:filled"),
            ),
            (
                "check_box",
                "Agree",
                json!({"type": "invoke"}),
                Shows("agree:true"),
            ),
            (
                "",
                "Log",
                json!({"type": "scroll", "direction": "down"}),
                Shows("scrolled"),
            ),
            (
                "button",
                "Save",
                json!({"type": "click"}),
                Refuses("shared_input"),
            ),
            (
                "combo_box",
                "Size",
                json!({"type": "invoke"}),
                Refuses("unverified_action"),
            ),
            (
                "",
                "New tab",
                json!({"type": "invoke"}),
                Refuses("unverified_action"),
            ),
        ],
        |_, _| browser.log(),
    );
}

#[test]
#[ignore = "types and needs Chromium on the desktop it runs on"]
fn a_chromium_program_is_operated_beside_a_typing_person() {
    chromium(Person::sit_down((0, 0, 200, 200)));
}

#[test]
#[ignore = "types and needs Chromium on the desktop it runs on"]
fn a_chromium_program_is_operated_behind_a_typing_person() {
    chromium(Person::sit_down((0, 0, 1280, 800)));
}
