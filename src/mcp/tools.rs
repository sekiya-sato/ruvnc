//! AI に見せる道具。接続名からビューアーを探し、画面と入力の依頼に直す。

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::image::{self, Area};
use super::link::{self, Event, Registration, Reply, Request, Screen, State};
use super::{USAGE, keys};
use crate::client;
use crate::config::{ClientSection, Config};

const POLL: Duration = Duration::from_millis(50);
/// 操作の結果が画面に出るのを調べる間隔。
const QUICK_POLL: Duration = Duration::from_millis(8);
/// 操作の後、画面が変わり始めるのを待つ時間。変わらない操作もある。
const REACTION: Duration = Duration::from_millis(400);
/// 変わり始めた画面が落ち着くのを待つ時間。動画などでは落ち着かない。
const SETTLE: Duration = Duration::from_millis(1500);
const SETTLED_MS: u64 = 120;
/// 接続した直後や AI 操作をオンにした直後に、画面が届くのを待つ時間。
const SCREEN_WAIT: Duration = Duration::from_secs(5);
/// ビューアーが開くのを 1 回の呼び出しで待つ時間。Codex は既定で 60 秒しか待たない。
const OPEN_WAIT: Duration = Duration::from_secs(45);
const COPY_WAIT: Duration = Duration::from_secs(2);
/// 画面がこの時間変わらなければ、落ち着いたとみなす。
const STABLE_MS: u64 = 500;
const MAX_WAIT: u64 = 30;
const MAX_TYPED: usize = 2000;
/// 続けて貼り付けるときの間隔。
const PASTE_GAP_MS: u32 = 150;
const MAX_ACTIONS: usize = 50;
const MAX_PAUSE: u64 = 10_000;

type Answer = Result<Vec<Value>, String>;

fn text(text: impl Into<String>) -> Value {
    json!({ "type": "text", "text": text.into() })
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// この MCP サーバーが開いたビューアー。
struct Opened {
    name: String,
    child: Child,
    /// 標準エラーの末尾。開けなかった理由を伝えるため。
    output: Arc<Mutex<String>>,
}

pub struct Tools {
    /// `--connection` で渡された、JSON にない接続先 (名前, 接続先)。
    declared: Vec<(String, String)>,
    /// JSON にない接続先を開くときの、クライアントの起動引数。
    options: Vec<String>,
    opened: Vec<Opened>,
    /// 接続ごとの、最後に渡した画面の大きさと通し番号。
    seen: HashMap<String, ((u16, u16), u64)>,
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// 道具の一覧 (名前, 説明, 引数, 必須の引数, 読み取りだけか)。
fn table() -> Vec<(&'static str, &'static str, Value, Vec<&'static str>, bool)> {
    let connection = json!({
        "type": "string",
        "description": "Connection name from list_connections."
    });
    let x = json!({ "type": "integer", "minimum": 0, "description": "X in full-screenshot pixels." });
    let y = json!({ "type": "integer", "minimum": 0, "description": "Y in full-screenshot pixels." });
    let shot = json!({
        "type": "boolean", "default": false,
        "description": "Also return a screenshot once the screen has reacted and settled. Faster than a separate screenshot call."
    });
    let button = json!({ "type": "string", "enum": ["left", "right", "middle"], "default": "left" });
    vec![
        (
            "list_connections",
            "List remote desktop connections: whether a viewer is running and whether the user allows AI control.",
            json!({}),
            vec![],
            true,
        ),
        (
            "connect",
            "Open a ruVNC viewer for a connection that is not running. Give a name from list_connections, or a target (host, host:display or host::port) that is not configured. For targets not in ruvnc.json, ruVNC asks the user for approval in a dialog every time. Do not retry a declined target unless the user asks.",
            json!({
                "connection": { "type": "string", "description": "Name of a listed connection, or a name to give to the new target." },
                "target": { "type": "string", "description": "Address of a server that is not in ruvnc.json." },
            }),
            vec![],
            false,
        ),
        (
            "disconnect",
            "Close a viewer that was opened by the connect tool.",
            json!({ "connection": connection }),
            vec!["connection"],
            false,
        ),
        (
            "screenshot",
            "Get the remote screen as an image. The mouse pointer is not drawn. Large screens are scaled down; use region to zoom in on small text. Coordinates for other tools always refer to the full screenshot, never to a zoomed region.",
            json!({
                "connection": connection,
                "region": {
                    "type": "array", "items": { "type": "integer", "minimum": 0 }, "minItems": 4, "maxItems": 4,
                    "description": "Zoom: [x, y, width, height] in full-screenshot pixels."
                },
            }),
            vec!["connection"],
            true,
        ),
        (
            "wait",
            "Wait until the remote screen changes from the last screenshot, or until it stops changing.",
            json!({
                "connection": connection,
                "until": { "type": "string", "enum": ["change", "stable"] },
                "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": MAX_WAIT, "default": 10 },
            }),
            vec!["connection", "until"],
            true,
        ),
        (
            "click",
            "Click on the remote screen.",
            json!({
                "connection": connection, "x": x, "y": y, "button": button,
                "count": { "type": "integer", "minimum": 1, "maximum": 3, "default": 1, "description": "2 for a double click." },
                "modifiers": { "type": "string", "description": "Keys held while clicking, such as \"ctrl\" or \"ctrl+shift\"." },
                "screenshot": shot,
            }),
            vec!["connection", "x", "y"],
            false,
        ),
        (
            "move_mouse",
            "Move the remote mouse pointer without clicking (hover).",
            json!({ "connection": connection, "x": x, "y": y, "screenshot": shot }),
            vec!["connection", "x", "y"],
            false,
        ),
        (
            "drag",
            "Press a mouse button at one point, move, and release at another.",
            json!({
                "connection": connection, "x": x, "y": y, "to_x": x, "to_y": y, "button": button,
                "screenshot": shot,
            }),
            vec!["connection", "x", "y", "to_x", "to_y"],
            false,
        ),
        (
            "scroll",
            "Turn the mouse wheel at a point.",
            json!({
                "connection": connection, "x": x, "y": y,
                "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                "amount": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3, "description": "Wheel notches." },
                "screenshot": shot,
            }),
            vec!["connection", "x", "y", "direction"],
            false,
        ),
        (
            "press_keys",
            "Press keys, such as \"enter\", \"ctrl+s\", \"win+r\" or \"alt+f4\". Separate chords pressed one after another with spaces: \"ctrl+k ctrl+s\".",
            json!({
                "connection": connection,
                "keys": { "type": "string" },
                "repeat": { "type": "integer", "minimum": 1, "maximum": 50, "default": 1 },
                "screenshot": shot,
            }),
            vec!["connection", "keys"],
            false,
        ),
        (
            "type_text",
            "Type short text as key presses into the focused control. A line break presses Enter. If a Japanese or other IME is on, the letters go through it; use paste_text for long or non-English text.",
            json!({ "connection": connection, "text": { "type": "string", "maxLength": MAX_TYPED }, "screenshot": shot }),
            vec!["connection", "text"],
            false,
        ),
        (
            "paste_text",
            "Put text on the remote clipboard and press Ctrl+V. Fast, and not affected by the IME. Replaces the remote clipboard.",
            json!({
                "connection": connection,
                "text": { "type": "string" },
                "keys": { "type": "string", "default": "ctrl+v", "description": "Paste shortcut, such as \"ctrl+shift+v\" for some terminals." },
                "screenshot": shot,
            }),
            vec!["connection", "text"],
            false,
        ),
        (
            "run_actions",
            "Run several input actions in order with one call, then return a screenshot. Much faster than separate calls: use it whenever the next steps do not depend on seeing the screen in between, such as filling in a form. All actions are checked before the first one is sent. Each action takes the arguments of the tool with the same name, without connection and screenshot.",
            json!({
                "connection": connection,
                "actions": {
                    "type": "array", "minItems": 1, "maxItems": MAX_ACTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["click", "move_mouse", "drag", "scroll", "press_keys", "type_text", "paste_text", "pause"] },
                            "x": x, "y": y, "to_x": x, "to_y": y,
                            "button": button,
                            "count": { "type": "integer", "minimum": 1, "maximum": 3 },
                            "modifiers": { "type": "string" },
                            "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                            "amount": { "type": "integer", "minimum": 1, "maximum": 50 },
                            "keys": { "type": "string" },
                            "repeat": { "type": "integer", "minimum": 1, "maximum": 50 },
                            "text": { "type": "string" },
                            "ms": { "type": "integer", "minimum": 1, "maximum": MAX_PAUSE, "description": "For pause: wait for a window to open, for example." },
                        },
                        "required": ["action"],
                        "additionalProperties": false,
                    },
                },
                "screenshot": { "type": "boolean", "default": true },
            }),
            vec!["connection", "actions"],
            false,
        ),
        (
            "read_clipboard",
            "Get the text last copied on the remote computer, or put there by paste_text, while AI control was on. With copy, press Ctrl+C first and return the newly copied text; more exact than reading text from a screenshot.",
            json!({ "connection": connection, "copy": { "type": "boolean", "default": false } }),
            vec!["connection"],
            false,
        ),
    ]
}

pub fn definitions() -> Vec<Value> {
    table()
        .into_iter()
        .map(|(name, description, properties, required, read_only)| {
            json!({
                "name": name,
                "description": description,
                "inputSchema": schema(properties, &required),
                "annotations": {
                    "readOnlyHint": read_only,
                    "destructiveHint": !read_only,
                    "openWorldHint": true,
                },
            })
        })
        .collect()
}

pub fn exists(name: &str) -> bool {
    table().iter().any(|tool| tool.0 == name)
}

/// 引数を型と範囲を確かめて取り出す。
struct Arguments<'a>(&'a Value);

impl<'a> Arguments<'a> {
    fn string(&self, name: &str) -> Result<Option<&'a str>, String> {
        match &self.0[name] {
            Value::Null => Ok(None),
            Value::String(value) => Ok(Some(value)),
            _ => Err(format!("{name} must be a string")),
        }
    }

    fn required(&self, name: &str) -> Result<&'a str, String> {
        self.string(name)?.ok_or(format!("{name} is required"))
    }

    fn number(&self, name: &str, range: std::ops::RangeInclusive<u64>) -> Result<Option<u32>, String> {
        match &self.0[name] {
            Value::Null => Ok(None),
            value => value
                .as_u64()
                .filter(|number| range.contains(number))
                .map(|number| Some(number as u32))
                .ok_or(format!(
                    "{name} must be an integer from {} to {}",
                    range.start(),
                    range.end()
                )),
        }
    }

    fn flag(&self, name: &str) -> Result<bool, String> {
        match &self.0[name] {
            Value::Null => Ok(false),
            Value::Bool(value) => Ok(*value),
            _ => Err(format!("{name} must be true or false")),
        }
    }

    /// 枠の座標を接続先の座標にする。
    fn point(&self, x: &str, y: &str, size: (u16, u16)) -> Result<(u16, u16), String> {
        let frame = image::fit(size.0.into(), size.1.into());
        let coordinate = |name: &str, frame: usize, screen: u16| {
            self.number(name, 0..=frame as u64 - 1)?
                .map(|value| image::to_screen(value, frame, screen))
                .ok_or(format!("{name} is required"))
        };
        Ok((
            coordinate(x, frame.0, size.0)?,
            coordinate(y, frame.1, size.1)?,
        ))
    }

    fn button(&self) -> Result<u8, String> {
        match self.string("button")?.unwrap_or("left") {
            "left" => Ok(1),
            "middle" => Ok(2),
            "right" => Ok(4),
            other => Err(format!("unknown button \"{other}\"")),
        }
    }
}

/// 入力の道具を、送る入力の並びにする。
fn input_events(tool: &str, args: &Arguments, size: (u16, u16)) -> Result<Vec<Event>, String> {
    let pointer = |(x, y): (u16, u16), buttons| Event::Pointer { x, y, buttons };
    match tool {
        "press_keys" => {
            let repeat = args.number("repeat", 1..=50)?.unwrap_or(1);
            return keys::press(args.required("keys")?, repeat);
        }
        "type_text" => {
            let typed = args.required("text")?;
            if typed.chars().count() > MAX_TYPED {
                return Err(format!(
                    "text is longer than {MAX_TYPED} characters; use paste_text"
                ));
            }
            return keys::type_text(typed);
        }
        _ => (),
    }
    let at = args.point("x", "y", size)?;
    let mut events = vec![pointer(at, 0)];
    match tool {
        "move_mouse" => (),
        "click" => {
            let button = args.button()?;
            let count = args.number("count", 1..=3)?.unwrap_or(1);
            let modifiers = args
                .string("modifiers")?
                .filter(|keys| !keys.trim().is_empty())
                .map(|keys| keys::chord(keys.trim()))
                .transpose()?
                .unwrap_or_default();
            keys::hold(&mut events, &modifiers, true);
            events.push(Event::Wait(10));
            for _ in 0..count {
                events.extend([
                    pointer(at, button),
                    Event::Wait(15),
                    pointer(at, 0),
                    Event::Wait(15),
                ]);
            }
            keys::hold(&mut events, &modifiers, false);
        }
        "drag" => {
            const STEPS: i32 = 10;
            let button = args.button()?;
            let to = args.point("to_x", "to_y", size)?;
            events.extend([Event::Wait(10), pointer(at, button), Event::Wait(40)]);
            for step in 1..=STEPS {
                let between = |from: u16, to: u16| {
                    (i32::from(from) + (i32::from(to) - i32::from(from)) * step / STEPS) as u16
                };
                events.push(pointer((between(at.0, to.0), between(at.1, to.1)), button));
                events.push(Event::Wait(8));
            }
            events.extend([Event::Wait(40), pointer(to, 0)]);
        }
        "scroll" => {
            let wheel = match args.required("direction")? {
                "up" => 8,
                "down" => 16,
                "left" => 32,
                "right" => 64,
                other => return Err(format!("unknown direction \"{other}\"")),
            };
            events.push(Event::Wait(10));
            for _ in 0..args.number("amount", 1..=50)?.unwrap_or(3) {
                events.extend([pointer(at, wheel), pointer(at, 0), Event::Wait(4)]);
            }
        }
        _ => return Err(format!("{tool} is not an input tool")),
    }
    Ok(events)
}

/// 操作を送る単位。
#[derive(Debug, PartialEq)]
enum Step {
    Input(Vec<Event>),
    /// 接続先のクリップボードに入れる。
    Clipboard(String),
}

fn steps(tool: &str, args: &Arguments, size: (u16, u16)) -> Result<Vec<Step>, String> {
    if tool != "paste_text" {
        return input_events(tool, args, size).map(|events| vec![Step::Input(events)]);
    }
    let shortcut = keys::press(args.string("keys")?.unwrap_or("ctrl+v"), 1)?;
    Ok(vec![
        Step::Clipboard(args.required("text")?.to_owned()),
        Step::Input(shortcut),
    ])
}

/// `run_actions` の操作をすべて確かめて並べる。
fn batch(arguments: &Value, size: (u16, u16)) -> Result<Vec<Step>, String> {
    let actions = arguments["actions"]
        .as_array()
        .filter(|actions| (1..=MAX_ACTIONS).contains(&actions.len()))
        .ok_or(format!("actions must hold 1 to {MAX_ACTIONS} actions"))?;
    let mut all = Vec::new();
    let mut pasted = false;
    for (index, action) in actions.iter().enumerate() {
        let args = Arguments(action);
        let context = |error: String| format!("action {}: {error}; nothing was sent", index + 1);
        let tool = args.required("action").map_err(context)?;
        let next = if tool == "pause" {
            args.number("ms", 1..=MAX_PAUSE)
                .and_then(|ms| ms.ok_or("ms is required".into()))
                .map(|ms| vec![Step::Input(vec![Event::Wait(ms)])])
        } else {
            steps(tool, &args, size)
        }
        .map_err(context)?;
        // 前の貼り付けをアプリが読み終える前に、クリップボードを書き換えない。
        if tool == "paste_text" && std::mem::replace(&mut pasted, true) {
            all.push(Step::Input(vec![Event::Wait(PASTE_GAP_MS)]));
        }
        all.extend(next);
    }
    let waits: u64 = all
        .iter()
        .map(|step| match step {
            Step::Input(events) => events.iter().map(Event::wait_ms).sum(),
            Step::Clipboard(_) => 0,
        })
        .sum();
    if waits > link::MAX_WAIT_MS {
        return Err("the actions take too long; split them into several calls".into());
    }
    Ok(all)
}

/// 続く入力を 1 回の依頼にまとめる。
fn merge(steps: Vec<Step>) -> Vec<Step> {
    let mut merged: Vec<Step> = Vec::new();
    for step in steps {
        match (merged.last_mut(), step) {
            (Some(Step::Input(events)), Step::Input(more)) => events.extend(more),
            (_, step) => merged.push(step),
        }
    }
    merged
}

/// 操作の結果が画面に出て、落ち着くまで待つ。`before` は操作前の通し番号。
fn settle(viewer: &Registration, before: u64) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let state = viewer.state().map_err(message)?;
        let elapsed = started.elapsed();
        let done = if state.sequence == before {
            elapsed >= REACTION
        } else {
            // 操作の途中の変化だけで終わりにしないよう、操作の後も少し見る。
            state.idle_ms >= SETTLED_MS && elapsed.as_millis() as u64 >= SETTLED_MS
        };
        if done || elapsed >= SETTLE {
            return Ok(());
        }
        std::thread::sleep(QUICK_POLL);
    }
}

fn viewers() -> Result<Vec<(Registration, State)>, String> {
    link::directory()
        .and_then(|directory| link::running(&directory))
        .map_err(message)
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

fn configured() -> Result<Option<ClientSection>, String> {
    Config::load().map(|config| config.client).map_err(message)
}

impl Tools {
    /// 起動引数を読む。`--help` なら `None`。
    pub fn from_arguments(
        args: impl Iterator<Item = String>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let mut args = args.peekable();
        let (mut declared, mut options) = (Vec::new(), Vec::new());
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => return Ok(None),
                "--connection" => {
                    let value = args.next().ok_or("missing NAME=TARGET")?;
                    // 名前には = を使えるよう、最後の = で分ける (接続先には現れない)。
                    let (name, target) = value
                        .rsplit_once('=')
                        .filter(|(name, _)| !name.trim().is_empty())
                        .ok_or("--connection needs NAME=TARGET")?;
                    client::check_target(target)?;
                    declared.push((name.trim().to_owned(), target.to_owned()));
                }
                option if option.starts_with("--") => {
                    options.push(arg);
                    options.extend(args.next_if(|value| !value.starts_with("--")));
                }
                _ => return Err(format!("unknown argument: {arg}\n{USAGE}").into()),
            }
        }
        Ok(Some(Self {
            declared,
            options,
            opened: Vec::new(),
            seen: HashMap::new(),
        }))
    }

    pub fn call(&mut self, tool: &str, arguments: &Value) -> Answer {
        let args = Arguments(arguments);
        match tool {
            "list_connections" => return self.list(),
            "connect" => return self.connect(&args),
            "disconnect" => return self.disconnect(args.required("connection")?),
            _ => (),
        }
        let name = args.required("connection")?;
        let (viewer, state) = self.viewer(name)?;
        let name = viewer.name.clone();
        match tool {
            "screenshot" => self.screenshot(&viewer, args.0),
            "wait" => self.wait(&viewer, &state, &args),
            "read_clipboard" => {
                let (before, _) = clipboard(&viewer)?;
                if !args.flag("copy")? {
                    return match clipboard(&viewer)?.1 {
                        Some(copied) => Ok(vec![text(copied)]),
                        None => Err("no text has been copied on the remote computer since AI control was turned on; use copy to press Ctrl+C now".into()),
                    };
                }
                send(&viewer, &state, keys::press("ctrl+c", 1)?)?;
                let deadline = Instant::now() + COPY_WAIT;
                loop {
                    let (serial, copied) = clipboard(&viewer)?;
                    if serial != before {
                        return Ok(vec![text(copied.unwrap_or_default())]);
                    }
                    if Instant::now() >= deadline {
                        // 内容が変わらないコピーは届かないので、選択がない場合と区別できない。
                        return match copied {
                            Some(copied) => Ok(vec![
                                text("No new text arrived: either the selection equals the text already on the remote clipboard (below), or no text is selected."),
                                text(copied),
                            ]),
                            None => Err("no text was copied; check that text is selected".into()),
                        };
                    }
                    std::thread::sleep(POLL);
                }
            }
            _ => {
                let size = (state.width, state.height);
                if self.seen.get(&name).is_some_and(|(seen, _)| *seen != size) {
                    self.seen.remove(&name);
                    return Err(
                        "the remote screen size changed; take a new screenshot first".into(),
                    );
                }
                let (steps, show) = if tool == "run_actions" {
                    let show = args.0["screenshot"].is_null() || args.flag("screenshot")?;
                    (batch(args.0, size)?, show)
                } else {
                    (steps(tool, &args, size)?, args.flag("screenshot")?)
                };
                for step in merge(steps) {
                    match step {
                        Step::Input(events) => send(&viewer, &state, events)?,
                        Step::Clipboard(text) => viewer
                            .request(&Request::WriteClipboard { text })
                            .map(drop)
                            .map_err(message)?,
                    }
                }
                if show {
                    settle(&viewer, state.sequence)?;
                    return self.screenshot(&viewer, &Value::Null);
                }
                Ok(vec![text("Done.")])
            }
        }
    }

    /// 接続名のビューアーを探す。同じ名前が複数あれば、AI 操作がオンのものを優先する。
    fn viewer(&self, name: &str) -> Result<(Registration, State), String> {
        let mut found: Vec<_> = viewers()?
            .into_iter()
            .filter(|(viewer, _)| same_name(&viewer.name, name))
            .collect();
        found.sort_by_key(|(_, state)| !state.enabled);
        if let Some(viewer) = found.into_iter().next() {
            return Ok(viewer);
        }
        Err(if self.known(name)? {
            format!("\"{name}\" is not running; call connect, or ask the user to open it")
        } else {
            format!("no connection is named \"{name}\"; call list_connections")
        })
    }

    fn known(&self, name: &str) -> Result<bool, String> {
        Ok(self.declared.iter().any(|(own, _)| same_name(own, name))
            || configured()?.is_some_and(|section| {
                section
                    .connections()
                    .iter()
                    .any(|entry| same_name(entry.label(), name))
            }))
    }

    fn list(&self) -> Answer {
        let running = viewers()?;
        let mut list: Vec<_> = running
            .iter()
            .map(|(viewer, state)| {
                json!({
                    "name": viewer.name,
                    "running": true,
                    "ai_control": if state.enabled { "on" } else { "off (the user must turn it on in the viewer toolbar)" },
                    "view_only": state.view_only,
                    "screen": format!("{}x{}", state.width, state.height),
                })
            })
            .collect();
        let section = configured()?;
        let names = section
            .iter()
            .flat_map(|section| section.connections())
            .map(|entry| (entry.label(), false))
            .chain(self.declared.iter().map(|(name, _)| (name.as_str(), true)));
        for (name, approval) in names {
            if !running.iter().any(|(viewer, _)| same_name(&viewer.name, name)) {
                list.push(json!({
                    "name": name,
                    "running": false,
                    "needs_user_approval": approval,
                }));
            }
        }
        if list.is_empty() {
            return Ok(vec![text(
                "No viewer is running and ruvnc.json has no connections. Use connect with a target; the user will be asked to approve it.",
            )]);
        }
        Ok(vec![text(Value::Array(list).to_string())])
    }

    fn connect(&mut self, args: &Arguments) -> Answer {
        let (name, target) = (args.string("connection")?, args.string("target")?);
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        let label = name.or(target).ok_or("give connection or target")?;
        if let Some((_, state)) = viewers()?
            .into_iter()
            .find(|(viewer, _)| same_name(&viewer.name, label))
        {
            return Ok(vec![connected(label, &state)]);
        }
        let label = label.to_owned();
        if !self.opened.iter_mut().any(|opened| {
            opened.name == label && matches!(opened.child.try_wait(), Ok(None))
        }) {
            let arguments = self.client_arguments(name, target)?;
            self.opened.retain(|opened| opened.name != label);
            self.opened.push(open(label.clone(), &arguments).map_err(message)?);
        }
        self.wait_opened(&label)
    }

    /// ビューアーの起動引数。JSON にある接続先は、JSON の設定だけで開く (AI 操作も `mcp` に従う)。
    /// ない接続先は `--mcp` を付ける。クライアントが、つなぐ前に利用者へ承認を求める。
    fn client_arguments(
        &self,
        name: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let section = configured()?;
        let entry = |name: &str| {
            section
                .iter()
                .flat_map(|section| section.connections())
                .any(|entry| same_name(entry.label(), name))
        };
        let target = match (name, target) {
            (Some(name), None) if entry(name) => {
                if name.starts_with('-') {
                    return Err("this connection name cannot be used on the command line".into());
                }
                return Ok(vec!["client".into(), name.into()]);
            }
            (Some(name), None) => self
                .declared
                .iter()
                .find(|(own, _)| same_name(own, name))
                .map(|(_, target)| target.as_str())
                .ok_or(format!(
                    "no connection is named \"{name}\"; call list_connections or give a target"
                ))?,
            (_, Some(target)) => target,
            (None, None) => return Err("give connection or target".into()),
        };
        client::check_target(target).map_err(message)?;
        if section
            .as_ref()
            .is_some_and(|section| client::configured(section, target))
        {
            return Err(
                "this target is already in ruvnc.json; use its name from list_connections".into(),
            );
        }
        if name.is_some_and(&entry) {
            return Err("that name belongs to another connection in ruvnc.json".into());
        }
        let mut arguments = vec!["client".to_owned(), target.to_owned()];
        arguments.extend(self.options.iter().cloned());
        if let Some(name) = name {
            arguments.extend(["--name".to_owned(), name.to_owned()]);
        }
        arguments.push("--mcp".into());
        Ok(arguments)
    }

    fn wait_opened(&mut self, name: &str) -> Answer {
        let index = self
            .opened
            .iter()
            .position(|opened| opened.name == name)
            .ok_or("the viewer is gone")?;
        let deadline = Instant::now() + OPEN_WAIT;
        loop {
            let opened = &mut self.opened[index];
            if let Some(status) = opened.child.try_wait().map_err(message)? {
                // 標準エラーを読み終えるのを待つ。
                std::thread::sleep(POLL);
                let output = opened
                    .output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .trim()
                    .to_owned();
                self.opened.remove(index);
                return Err(format!("could not connect ({status}): {output}"));
            }
            let pid = opened.child.id();
            if let Some((_, state)) = viewers()?.into_iter().find(|(viewer, _)| viewer.pid == pid) {
                return Ok(vec![connected(name, &state)]);
            }
            if Instant::now() >= deadline {
                return Ok(vec![text(
                    "The viewer is still opening. The user may need to approve the connection or enter the password on this computer. Call connect again with the same arguments to keep waiting.",
                )]);
            }
            std::thread::sleep(POLL);
        }
    }

    fn disconnect(&mut self, name: &str) -> Answer {
        let index = self
            .opened
            .iter()
            .position(|opened| same_name(&opened.name, name))
            .ok_or("only viewers opened by the connect tool can be closed; ask the user to close the window")?;
        let mut opened = self.opened.remove(index);
        let pid = opened.child.id();
        if let Some((viewer, _)) = viewers()?.into_iter().find(|(viewer, _)| viewer.pid == pid) {
            let _ = viewer.request(&Request::Close);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(opened.child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                opened.child.kill().map_err(message)?;
                let _ = opened.child.wait();
                break;
            }
            std::thread::sleep(POLL);
        }
        self.seen.remove(name);
        Ok(vec![text("Closed.")])
    }

    fn screenshot(&mut self, viewer: &Registration, args: &Value) -> Answer {
        let screen = screen(viewer)?;
        let size = (screen.width, screen.height);
        let (width, height) = (usize::from(size.0), usize::from(size.1));
        let frame = image::fit(width, height);
        let region = match &args["region"] {
            Value::Null => None,
            value => Some(
                serde_json::from_value::<[usize; 4]>(value.clone())
                    .ok()
                    .and_then(|region| area(region, frame, (width, height)))
                    .ok_or(format!(
                        "region must be [x, y, width, height] inside {}x{}",
                        frame.0, frame.1
                    ))?,
            ),
        };
        let shown = region.unwrap_or(Area {
            x: 0,
            y: 0,
            width,
            height,
        });
        let output = image::fit(shown.width, shown.height);
        let rgb = image::scale(&screen.pixels, width, shown, output);
        let image = image::encode(&rgb, output).map_err(message)?;
        self.seen
            .insert(viewer.name.clone(), (size, screen.sequence));
        let note = if region.is_some() {
            format!(
                "Zoomed region. Coordinates for other tools still refer to the full {}x{} screenshot.",
                frame.0, frame.1
            )
        } else {
            format!("Full screen; coordinates are 0-{} x 0-{}.", frame.0 - 1, frame.1 - 1)
        };
        Ok(vec![
            text(note),
            json!({ "type": "image", "data": image::base64(&image.bytes), "mimeType": image.mime }),
        ])
    }

    fn wait(&self, viewer: &Registration, state: &State, args: &Arguments) -> Answer {
        let timeout = args.number("timeout_seconds", 1..=MAX_WAIT)?.unwrap_or(10);
        let deadline = Instant::now() + Duration::from_secs(timeout.into());
        let since = self
            .seen
            .get(&viewer.name)
            .map_or(state.sequence, |(_, sequence)| *sequence);
        let until = args.required("until")?;
        if !matches!(until, "change" | "stable") {
            return Err("until must be change or stable".into());
        }
        loop {
            let state = viewer.state().map_err(message)?;
            let done = if until == "change" {
                state.sequence != since
            } else {
                state.idle_ms >= STABLE_MS
            };
            if done {
                return Ok(vec![text(if until == "change" {
                    "The screen changed."
                } else {
                    "The screen is stable."
                })]);
            }
            if Instant::now() >= deadline {
                return Ok(vec![text(if until == "change" {
                    "Timed out: the screen did not change."
                } else {
                    "Timed out: the screen is still changing."
                })]);
            }
            std::thread::sleep(POLL);
        }
    }
}

fn connected(name: &str, state: &State) -> Value {
    text(if state.enabled {
        format!("\"{name}\" is running and AI control is on.")
    } else {
        format!(
            "\"{name}\" is running but AI control is off. Ask the user to press the AI control button (robot icon) in the viewer toolbar."
        )
    })
}

fn open(name: String, arguments: &[String]) -> io::Result<Opened> {
    // 標準出力は MCP の通信に使っているので、渡さない。
    let mut child = Command::new(std::env::current_exe()?)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let output = output.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
                if output.len() > 2000 {
                    output.clear();
                }
                output.push_str(&String::from_utf8_lossy(&line));
                output.push('\n');
            }
        });
    }
    Ok(Opened {
        name,
        child,
        output,
    })
}

fn send(viewer: &Registration, state: &State, events: Vec<Event>) -> Result<(), String> {
    let request = Request::Input {
        size: (state.width, state.height),
        events,
    };
    viewer.request(&request).map(drop).map_err(message)
}

fn clipboard(viewer: &Registration) -> Result<(u64, Option<String>), String> {
    match viewer.request(&Request::ReadClipboard).map_err(message)? {
        Reply::Clipboard { serial, text } => Ok((serial, text)),
        _ => Err(link::unexpected().to_string()),
    }
}

fn screen(viewer: &Registration) -> Result<Screen, String> {
    let deadline = Instant::now() + SCREEN_WAIT;
    loop {
        if let Some(screen) = viewer.screen().map_err(message)? {
            return Ok(screen);
        }
        if Instant::now() >= deadline {
            return Err("the remote screen has not arrived yet; try again".into());
        }
        std::thread::sleep(POLL);
    }
}

/// 枠の上の範囲を、接続先の画素の範囲にする。
fn area([x, y, w, h]: [usize; 4], frame: (usize, usize), screen: (usize, usize)) -> Option<Area> {
    if w == 0 || h == 0 || x >= frame.0 || y >= frame.1 {
        return None;
    }
    let span = |start: usize, length: usize, frame: usize, screen: usize| {
        let end = start.saturating_add(length).min(frame);
        let first = start * screen / frame;
        (first, (end * screen).div_ceil(frame) - first)
    };
    let (x, width) = span(x, w, frame.0, screen.0);
    let (y, height) = span(y, h, frame.1, screen.1);
    Some(Area {
        x,
        y,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(tool: &str, arguments: Value) -> Result<Vec<Event>, String> {
        input_events(tool, &Arguments(&arguments), (1920, 1080))
    }

    #[test]
    fn clicks_use_screenshot_coordinates() {
        let frame = image::fit(1920, 1080);
        let click = events(
            "click",
            json!({ "x": frame.0 - 1, "y": 0, "button": "right", "count": 2, "modifiers": "ctrl" }),
        )
        .unwrap();
        let presses = click
            .iter()
            .filter(|event| {
                **event
                    == Event::Pointer {
                        x: 1919,
                        y: 0,
                        buttons: 4,
                    }
            })
            .count();
        assert_eq!(presses, 2);
        assert_eq!(
            click.last(),
            Some(&Event::Key {
                keysym: 0xffe3,
                down: false
            })
        );
        assert!(events("click", json!({ "x": frame.0, "y": 0 })).is_err());
        assert!(events("click", json!({ "x": -1, "y": 0 })).is_err());
        assert!(events("click", json!({ "y": 0 })).is_err());
    }

    #[test]
    fn drags_end_released_at_the_target() {
        let drag = events("drag", json!({ "x": 0, "y": 0, "to_x": 100, "to_y": 50 })).unwrap();
        let Some(Event::Pointer { x, y, buttons: 0 }) = drag.last() else {
            panic!("expected a release");
        };
        assert_eq!((*x, *y), (135, 67));
    }

    #[test]
    fn long_text_is_refused() {
        assert!(events("type_text", json!({ "text": "a".repeat(MAX_TYPED + 1) })).is_err());
        let longest = events("type_text", json!({ "text": "a".repeat(MAX_TYPED) })).unwrap();
        let waits: u64 = longest
            .iter()
            .map(Event::wait_ms)
            .sum();
        assert!(waits <= link::MAX_WAIT_MS);
    }

    #[test]
    fn batches_are_checked_first_and_merged() {
        let run = |actions: Value| batch(&json!({ "actions": actions }), (640, 360));
        let steps = merge(
            run(json!([
                { "action": "click", "x": 1, "y": 1 },
                { "action": "press_keys", "keys": "ctrl+a" },
                { "action": "paste_text", "text": "日本語" },
                { "action": "press_keys", "keys": "tab" },
                { "action": "pause", "ms": 100 },
            ]))
            .unwrap(),
        );
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1], Step::Clipboard("日本語".into()));
        let error = run(json!([
            { "action": "press_keys", "keys": "a" },
            { "action": "click", "x": 9999, "y": 1 },
        ]))
        .unwrap_err();
        assert!(error.starts_with("action 2:"), "{error}");
        assert!(run(json!([])).is_err());
        assert!(run(json!([{ "action": "screenshot" }])).is_err());
        assert!(run(json!(vec![json!({ "action": "pause", "ms": 10_000 }); 4])).is_err());
    }

    #[test]
    fn regions_map_to_screen_pixels() {
        let frame = image::fit(1920, 1080);
        assert_eq!(
            area([0, 0, frame.0, frame.1], frame, (1920, 1080)),
            Some(Area {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
        assert!(area([frame.0, 0, 10, 10], frame, (1920, 1080)).is_none());
        let edge = area([frame.0 - 1, frame.1 - 1, 500, 500], frame, (1920, 1080)).unwrap();
        assert!(edge.x + edge.width == 1920 && edge.y + edge.height == 1080);
    }

    #[test]
    fn connections_can_be_declared_on_the_command_line() {
        let parse = |args: &[&str]| Tools::from_arguments(args.iter().map(|arg| arg.to_string()));
        let tools = parse(&[
            "--connection",
            "検証=192.0.2.10::5901",
            "--tls-ca",
            "ca.pem",
            "--view-only",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(tools.declared[0].0, "検証");
        assert_eq!(tools.options, ["--tls-ca", "ca.pem", "--view-only"]);
        // JSON にない接続先は、必ず --mcp (接続前の承認) を付けて開く。
        let arguments = tools.client_arguments(Some("検証"), None).unwrap();
        assert_eq!(arguments[..2], ["client", "192.0.2.10::5901"]);
        assert_eq!(arguments.last().unwrap(), "--mcp");
        assert!(tools.client_arguments(None, Some("--password")).is_err());
        assert!(tools.client_arguments(Some("ない"), None).is_err());
        assert!(parse(&["--connection", "x"]).is_err());
        assert!(parse(&["x"]).is_err());
        assert!(parse(&["--help"]).unwrap().is_none());
    }
}
