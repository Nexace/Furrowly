//! Agent-driven browser sessions: snapshots with element refs, guarded input actions,
//! per-session limits and an idle reaper.
//!
//! Everything that touches the DOM runs in the page's `furrowly` isolated world
//! (`snapshot.js`), so page scripts can neither see nor forge refs. Input goes through
//! real CDP input events to the main frame only; iframes are listed, never entered.
//!
//! Residual windows (CDP cannot make a check and an input event atomic):
//! - `Type`: the focused element is re-checked by an eval immediately before
//!   `Input.insertText`; a page timer that fires in the one CDP round trip between the
//!   two can still move focus. A check right after the insert reports that as an error,
//!   but the text may already be in the other field.
//! - `Click`: the target is scrolled to the centre and given one animation frame, hit-tested
//!   (`elementFromPoint`, frames/objects count as covering), the pointer is moved there,
//!   and the hit test is run again (hover and scroll handlers have run by then) right
//!   before `mousePressed`. A page timer firing in the one round trip between that last
//!   check and the button press, or a `mousedown` handler that moves an overlay before
//!   `mouseReleased`, can still redirect the click.
//! - Shadow DOM: focus is followed through open shadow roots. A focused element that may
//!   host a closed shadow root is asked about via CDP (`DOM.describeNode`, pierce); if it
//!   hosts one, typing and keys other than Tab/Escape are refused. That CDP check adds a
//!   round trip, so after it the focus is checked once more before the insert.
//! - `Press`: a `keydown` handler can move focus before the key's default action; the
//!   move is detected after `keyDown` and reported as an error, but not undone.
//! - `Select`: identity of the focused `<select>` is checked atomically with the change;
//!   its attributes were checked for sensitivity one round trip earlier.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{OwnedMutexGuard, broadcast};
use url::Url;

use super::cdp::CdpEvent;
use super::safety::{ALLOWED_KEYS, FieldInfo, SessionLimits, clean, describe, sensitive_reason};
use super::{
    ActionResult, BrowserError, BrowserManager, PageAction, PageHandle, Screenshot, Target,
    WaitFor, lock,
};

const SCRIPT: &str = include_str!("snapshot.js");
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);
/// Inner budget for navigations and waits, so they finish before the action times out.
const INNER_TIMEOUT: Duration = Duration::from_secs(13);
/// How long after a click or key press a navigation may take to start.
const NAV_START: Duration = Duration::from_secs(1);
const MAX_SNAPSHOT: usize = 12_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub url: Url,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub url: Url,
    pub title: String,
    pub text: String,
    pub elements: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Click(Target),
    Type {
        target: Target,
        text: String,
        submit: bool,
    },
    Select {
        target: Target,
        value: String,
    },
    Scroll {
        down: bool,
        target: Option<Target>,
    },
    Press(String),
    Wait(WaitFor),
    Navigate(Url),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub url: Url,
    pub title: String,
    pub navigated: bool,
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOutput {
    pub url: Url,
    pub title: String,
    pub markdown: String,
    pub fetched_at: i64,
}

/// Actions, page loads and wall time used so far.
struct Budget {
    started: Instant,
    actions: u32,
    base_loads: u32,
    /// Main-frame loads that started but had not committed when their action ended;
    /// counted now, so the limit holds even if the commit comes later (may count twice).
    pending_loads: u32,
}

impl Budget {
    fn new(page: &PageHandle) -> Self {
        Budget {
            started: Instant::now(),
            actions: 0,
            base_loads: page.page_loads(),
            pending_loads: 0,
        }
    }

    fn alive(&self, l: &SessionLimits) -> Result<(), BrowserError> {
        if self.started.elapsed() >= l.wall_time {
            return Err(BrowserError::LimitReached("wall time"));
        }
        Ok(())
    }

    /// Counts one action; `navigating` actions also need a page load left.
    fn charge(
        &mut self,
        page: &PageHandle,
        l: &SessionLimits,
        navigating: bool,
    ) -> Result<(), BrowserError> {
        if self.actions >= l.max_actions {
            return Err(BrowserError::LimitReached("actions"));
        }
        self.alive(l)?;
        let loads = page.page_loads().saturating_sub(self.base_loads) + self.pending_loads;
        if loads > l.max_page_loads || (navigating && loads >= l.max_page_loads) {
            return Err(BrowserError::LimitReached("page loads"));
        }
        self.actions += 1;
        Ok(())
    }

    /// After an action: a load that started but has not committed yet still counts.
    fn loaded(&mut self, page: &PageHandle, started: bool, loads_before: u32) {
        if started && page.page_loads() == loads_before {
            self.pending_loads += 1;
        }
    }
}

struct Session {
    page: Arc<tokio::sync::Mutex<Option<PageHandle>>>,
    budget: Mutex<Budget>,
    last: Mutex<Instant>,
}

impl Session {
    fn touch(&self) {
        *lock(&self.last) = Instant::now();
    }

    /// When the reaper closes it: idle timeout or wall time, whichever is first.
    fn due(&self, l: &SessionLimits) -> Instant {
        (*lock(&self.last) + l.idle).min(lock(&self.budget).started + l.wall_time)
    }
}

#[derive(Default)]
pub(super) struct Sessions {
    map: Mutex<HashMap<String, Arc<Session>>>,
}

impl Sessions {
    fn get(&self, id: &str) -> Result<Arc<Session>, BrowserError> {
        lock(&self.map)
            .get(id)
            .cloned()
            .ok_or(BrowserError::SessionNotFound)
    }

    async fn close(&self, id: &str) -> Result<(), BrowserError> {
        let s = lock(&self.map)
            .remove(id)
            .ok_or(BrowserError::SessionNotFound)?;
        let page = s.page.lock().await.take();
        if let Some(p) = page {
            p.close().await;
        }
        Ok(())
    }
}

/// Closes the session once it is idle (or out of wall time). Holds no strong reference,
/// so dropping the manager ends it.
fn spawn_reaper(sessions: Weak<Sessions>, id: String, l: SessionLimits) {
    tokio::spawn(async move {
        loop {
            let due = {
                let Some(ss) = sessions.upgrade() else { return };
                let Ok(s) = ss.get(&id) else { return };
                s.due(&l)
            };
            if Instant::now() < due {
                tokio::time::sleep_until(due.into()).await;
                continue;
            }
            let Some(ss) = sessions.upgrade() else { return };
            let Ok(s) = ss.get(&id) else { return };
            // Waits for an action in flight, which touches the timer when it ends.
            let mut g = s.page.clone().lock_owned().await;
            if Instant::now() < s.due(&l) {
                continue;
            }
            lock(&ss.map).remove(&id);
            if let Some(p) = g.take() {
                drop(g);
                p.close().await;
            }
            return;
        }
    });
}

fn new_id() -> Result<String, BrowserError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| BrowserError::Launch("no OS randomness".into()))?;
    let mut s = String::with_capacity(32);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    Ok(s)
}

async fn timed<T>(f: impl Future<Output = Result<T, BrowserError>>) -> Result<T, BrowserError> {
    tokio::time::timeout(ACTION_TIMEOUT, f)
        .await
        .map_err(|_| BrowserError::Timeout)?
}

fn desc(v: &Value) -> String {
    describe(
        v["tag"].as_str().unwrap_or("element"),
        v["name"].as_str().unwrap_or(""),
    )
}

/// Runs one `snapshot.js` operation in the isolated world.
async fn js(page: &PageHandle, op: &str, arg: Value) -> Result<Value, BrowserError> {
    let v = page
        .eval(&format!("({SCRIPT})({}, {arg})", json!(op)), false)
        .await?;
    let Some(code) = v["error"].as_str() else {
        return Ok(v);
    };
    let refused = |m: String| BrowserError::Refused(m);
    Err(match code {
        "stale" => refused(format!(
            "no element for ref {} (unknown or stale; take a new snapshot)",
            clean(arg["target"]["Ref"].as_str().unwrap_or(""), 32)
        )),
        "noselector" => refused("no element matches the selector".into()),
        "badselector" => refused("invalid selector".into()),
        "badtarget" => refused("invalid target".into()),
        "frame" => refused("iframes are not traversed".into()),
        "file" => refused("file uploads are not supported".into()),
        "offscreen" => refused(format!("{} is not in the viewport", desc(&v["desc"]))),
        "focus" => refused("focus moved away from the target".into()),
        "nooption" => refused("no option matches the value".into()),
        _ => BrowserError::Cdp("page script failed".into()),
    })
}

/// Refusal for a focused element whose closed shadow tree may hold the real field.
const HOST_REFUSAL: &str = "custom element (cannot verify the field)";

/// Fails closed: a field that cannot be read counts as sensitive.
fn refuse_sensitive(v: &Value) -> Result<(), BrowserError> {
    let f: FieldInfo = serde_json::from_value(v.clone())
        .map_err(|_| BrowserError::Refused("could not read the field".into()))?;
    match sensitive_reason(&f) {
        Some(why) => Err(BrowserError::Refused(why.into())),
        None => Ok(()),
    }
}

/// The deepest focused element (from `active`/`focus`/`still`) is in the main frame and
/// not sensitive.
fn check_active(v: &Value) -> Result<(), BrowserError> {
    refuse_sensitive(&v["field"])?;
    if v["frame"] == true {
        return Err(BrowserError::Refused("focus is inside a frame".into()));
    }
    Ok(())
}

/// As `check_active`, and focus is still on the element being typed into.
fn check_focus(v: &Value) -> Result<(), BrowserError> {
    check_active(v)?;
    if v["same"] != true {
        return Err(BrowserError::Refused(format!(
            "focus moved away from the target to {}",
            desc(&v["desc"])
        )));
    }
    Ok(())
}

/// ` (password field)` when the focused element in `v` is sensitive, for steal reports.
fn why(v: &Value) -> String {
    match check_active(v) {
        Err(BrowserError::Refused(m)) => format!(" ({m})"),
        _ => String::new(),
    }
}

/// True when the focused element hosts an author shadow tree that the isolated world
/// cannot see into (closed): only CDP, piercing, can tell. Fails closed.
async fn hides_focus(page: &PageHandle, v: &Value) -> Result<bool, BrowserError> {
    if v["unknown"] != true {
        return Ok(false);
    }
    let p = page.p();
    page.eval("0", false).await?; // makes sure the isolated world exists
    let world = p
        .state
        .world()
        .ok_or_else(|| BrowserError::Cdp("no isolated world".into()))?;
    let r = p
        .call(
            "Runtime.evaluate",
            json!({"expression": format!("({SCRIPT})(\"deepEl\", {{}})"),
                   "contextId": world, "returnByValue": false}),
        )
        .await?;
    let Some(obj) = r["result"]["objectId"].as_str() else {
        return Ok(true);
    };
    let d = p
        .call(
            "DOM.describeNode",
            json!({"objectId": obj, "depth": 1, "pierce": true}),
        )
        .await;
    let _ = p
        .call("Runtime.releaseObject", json!({"objectId": obj}))
        .await;
    Ok(d?["node"]["shadowRoots"]
        .as_array()
        .is_some_and(|rs| rs.iter().any(|s| s["shadowRootType"] != "user-agent")))
}

async fn type_text(
    page: &PageHandle,
    target: Option<&Target>,
    text: &str,
    submit: bool,
    l: &SessionLimits,
) -> Result<bool, BrowserError> {
    if text.chars().count() > l.max_type_chars {
        return Err(BrowserError::LimitReached("typed text"));
    }
    let host = || BrowserError::Refused(HOST_REFUSAL.into());
    match target {
        Some(t) => {
            let info = js(page, "info", json!({"target": t})).await?;
            refuse_sensitive(&info["field"])?;
            if info["frame"] == true {
                return Err(BrowserError::Refused("iframes are not traversed".into()));
            }
            if info["editable"] != true {
                return Err(BrowserError::Refused(format!(
                    "{} is not a text field",
                    desc(&info["desc"])
                )));
            }
            let f = js(page, "focus", json!({"target": t})).await?;
            check_focus(&f)?;
            if hides_focus(page, &f).await? {
                return Err(host());
            }
        }
        None => {
            let a = js(page, "adopt", json!({})).await?;
            check_active(&a)?;
            if a["editable"] != true {
                return Err(BrowserError::Refused("no text field has focus".into()));
            }
            if hides_focus(page, &a).await? {
                return Err(host());
            }
        }
    }
    if !text.is_empty() {
        // Re-checked immediately before the insert (see the module docs for the window).
        let v = js(page, "still", json!({})).await?;
        check_focus(&v)?;
        if hides_focus(page, &v).await? {
            return Err(host());
        }
        if v["unknown"] == true {
            // The CDP round trip above came after the last check: check once more.
            check_focus(&js(page, "still", json!({})).await?)?;
        }
        page.p()
            .call("Input.insertText", json!({"text": text}))
            .await?;
        let v = js(page, "still", json!({})).await?;
        if check_focus(&v).is_err() || hides_focus(page, &v).await.unwrap_or(true) {
            return Err(BrowserError::Refused(format!(
                "focus moved while typing to {}{}; the text may have gone there",
                desc(&v["desc"]),
                why(&v)
            )));
        }
    }
    if submit {
        return press(page, "Enter").await;
    }
    Ok(false)
}

/// `(key, code, keyCode, text)` for CDP key events.
fn key_def(k: &str) -> (&'static str, &'static str, i64, &'static str) {
    match k {
        "Enter" => ("Enter", "Enter", 13, "\r"),
        "Tab" => ("Tab", "Tab", 9, ""),
        "Escape" => ("Escape", "Escape", 27, ""),
        "Backspace" => ("Backspace", "Backspace", 8, ""),
        "Delete" => ("Delete", "Delete", 46, ""),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, ""),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, ""),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, ""),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, ""),
        "PageUp" => ("PageUp", "PageUp", 33, ""),
        "PageDown" => ("PageDown", "PageDown", 34, ""),
        "Home" => ("Home", "Home", 36, ""),
        "End" => ("End", "End", 35, ""),
        _ => (" ", "Space", 32, " "),
    }
}

/// `Ok(true)` when the main frame started loading afterwards.
async fn press(page: &PageHandle, key: &str) -> Result<bool, BrowserError> {
    if !ALLOWED_KEYS.contains(&key) {
        return Err(BrowserError::Refused(format!(
            "key {:?} is not allowed",
            clean(key, 32)
        )));
    }
    let a = js(page, "active", json!({})).await?;
    // Tab and Escape only move focus away, so they stay allowed everywhere.
    let guarded = !matches!(key, "Tab" | "Escape");
    if guarded {
        check_active(&a).map_err(|e| match e {
            BrowserError::Refused(m) => {
                BrowserError::Refused(format!("{m}: only Tab and Escape may be pressed"))
            }
            e => e,
        })?;
        if hides_focus(page, &a).await? {
            return Err(BrowserError::Refused(HOST_REFUSAL.into()));
        }
    }
    let (key, code, vk, text) = key_def(key);
    let p = page.p();
    let events = p.proc.conn.events();
    let mut down = json!({
        "type": if text.is_empty() { "rawKeyDown" } else { "keyDown" },
        "key": key, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk,
    });
    if !text.is_empty() {
        down["text"] = text.into();
        down["unmodifiedText"] = text.into();
    }
    p.call("Input.dispatchKeyEvent", down).await?;
    // A `keydown` handler may have moved focus; the key cannot be taken back, but a move
    // to a field we would have refused is reported. (An eval error here means the page
    // is navigating away, which is no steal.)
    let moved = match guarded {
        true => js(page, "still", json!({}))
            .await
            .ok()
            .filter(|v| v["same"] != true),
        false => None,
    };
    p.call(
        "Input.dispatchKeyEvent",
        json!({"type": "keyUp", "key": key, "code": code,
               "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk}),
    )
    .await?;
    if let Some(v) = moved
        && (check_active(&v).is_err() || hides_focus(page, &v).await.unwrap_or(true))
    {
        return Err(BrowserError::Refused(format!(
            "focus moved during the key press to {}{}",
            desc(&v["desc"]),
            why(&v)
        )));
    }
    Ok(settle(page, events).await)
}

/// `Ok(true)` when the main frame started loading afterwards.
async fn click(page: &PageHandle, t: &Target) -> Result<bool, BrowserError> {
    let covered =
        |v: &Value| BrowserError::Refused(format!("element is covered by {}", desc(&v["cover"])));
    let pt = js(page, "point", json!({"target": t})).await?;
    if pt["ok"] != true {
        return Err(covered(&pt));
    }
    let (x, y) = (
        pt["x"].as_f64().unwrap_or(0.0),
        pt["y"].as_f64().unwrap_or(0.0),
    );
    let p = page.p();
    let mouse = |ty: &str, button: &str, buttons: u8| json!({"type": ty, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": 1});
    p.call("Input.dispatchMouseEvent", mouse("mouseMoved", "none", 0))
        .await?;
    // Hover handlers have run by now: hit-test again right before the button goes down.
    let hit = js(page, "hit", json!({"target": t, "x": x, "y": y})).await?;
    if hit["ok"] != true {
        return Err(covered(&hit));
    }
    let events = p.proc.conn.events();
    p.call("Input.dispatchMouseEvent", mouse("mousePressed", "left", 1))
        .await?;
    p.call(
        "Input.dispatchMouseEvent",
        mouse("mouseReleased", "left", 0),
    )
    .await?;
    Ok(settle(page, events).await)
}

/// After input: if the main frame starts loading within a second, wait for it to finish.
/// Returns whether it started.
async fn settle(page: &PageHandle, mut events: broadcast::Receiver<CdpEvent>) -> bool {
    let p = page.p();
    let start = tokio::time::Instant::now();
    let mut deadline = start + NAV_START;
    let mut loading = false;
    loop {
        let ev = match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => return loading,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Ok(ev)) => ev,
        };
        if ev.session.as_deref() != Some(p.session.as_str()) {
            continue;
        }
        let main = ev.params["frameId"].as_str() == Some(p.target.as_str());
        match ev.method.as_str() {
            "Page.frameStartedLoading" | "Page.frameRequestedNavigation" if main && !loading => {
                loading = true;
                deadline = start + INNER_TIMEOUT;
            }
            "Page.loadEventFired" if loading => return true,
            "Page.frameStoppedLoading" if main && loading => return true,
            _ => {}
        }
    }
}

/// Could this action load a page? Conservative: every click and Enter/Space press.
fn may_navigate(a: &Action) -> bool {
    match a {
        Action::Navigate(_) | Action::Click(_) => true,
        Action::Type { submit, .. } => *submit,
        Action::Press(k) => matches!(k.as_str(), "Enter" | "Space"),
        _ => false,
    }
}

/// `Ok(true)` when the main frame started loading.
async fn perform(page: &PageHandle, a: &Action, l: &SessionLimits) -> Result<bool, BrowserError> {
    match a {
        Action::Click(t) => click(page, t).await,
        Action::Type {
            target,
            text,
            submit,
        } => type_text(page, Some(target), text, *submit, l).await,
        Action::Select { target, value } => {
            let info = js(page, "info", json!({"target": target})).await?;
            refuse_sensitive(&info["field"])?;
            if info["field"]["tag"] != "select" {
                return Err(BrowserError::Refused(format!(
                    "{} is not a select",
                    desc(&info["desc"])
                )));
            }
            check_focus(&js(page, "focus", json!({"target": target})).await?)?;
            js(page, "select", json!({"value": value}))
                .await
                .map(|_| false)
        }
        Action::Scroll { down, target } => {
            js(page, "scroll", json!({"down": down, "target": target}))
                .await
                .map(|_| false)
        }
        Action::Press(k) => press(page, k).await,
        Action::Wait(w) => page.wait(w, INNER_TIMEOUT).await.map(|()| false),
        Action::Navigate(u) => page.navigate(u, INNER_TIMEOUT).await.map(|_| true),
    }
}

fn parse_url(v: &Value) -> Url {
    v.as_str()
        .and_then(|u| Url::parse(u).ok())
        .unwrap_or_else(|| Url::parse("about:blank").expect("valid"))
}

fn title_of(v: &Value) -> String {
    clean(v["title"].as_str().unwrap_or(""), 300)
}

/// One snapshot line; names, values and options are JSON-quoted so page text cannot
/// start a line of its own.
fn item_line(it: &Value) -> String {
    let q = |s: &str| serde_json::to_string(&clean(s, 80)).unwrap_or_default();
    let kind = clean(it["kind"].as_str().unwrap_or("element"), 16);
    let mut l = format!(
        "[{}] {kind} {}",
        clean(it["ref"].as_str().unwrap_or(""), 12),
        q(it["name"].as_str().unwrap_or(""))
    );
    match kind.as_str() {
        "link" => {
            if let Some(h) = it["href"].as_str().and_then(|h| Url::parse(h).ok()) {
                let _ = write!(l, " -> {h}");
            }
        }
        "iframe" => l.push_str(" (not traversed)"),
        "file" => l.push_str(" (uploads not supported)"),
        _ => {}
    }
    let typable = kind == "password" || it.get("value").is_some();
    let sensitive = serde_json::from_value::<FieldInfo>(it["field"].clone())
        .map_or(true, |f| sensitive_reason(&f).is_some());
    if typable && (sensitive || kind == "password") {
        l.push_str(" (typing refused)");
        return l;
    }
    if let Some(v) = it["value"].as_str() {
        let _ = write!(l, " value={}", q(v));
    }
    if let Some(o) = it["options"].as_array() {
        let o: Vec<String> = o
            .iter()
            .map(|o| clean(o.as_str().unwrap_or(""), 80))
            .collect();
        let _ = write!(
            l,
            " options={}",
            serde_json::to_string(&o).unwrap_or_default()
        );
    }
    if let Some(c) = it["checked"].as_bool() {
        let _ = write!(l, " checked={c}");
    }
    l
}

fn format_snapshot(v: &Value) -> Snapshot {
    let (url, title) = (parse_url(&v["url"]), title_of(v));
    let mut text = format!("Page: {title}\nURL: {url}");
    let mut elements = 0;
    let mut truncated = v["more"] == true;
    for it in v["items"].as_array().into_iter().flatten() {
        let line = item_line(it);
        if text.len() + 1 + line.len() > MAX_SNAPSHOT {
            truncated = true;
            break;
        }
        text.push('\n');
        text.push_str(&line);
        elements += 1;
    }
    Snapshot {
        url,
        title,
        text,
        elements,
        truncated,
    }
}

async fn outcome(page: &PageHandle, loads_before: u32) -> Result<ActionOutcome, BrowserError> {
    let st = js(page, "state", json!({})).await?;
    Ok(ActionOutcome {
        url: parse_url(&st["url"]),
        title: title_of(&st),
        navigated: page.page_loads() > loads_before,
        notices: page.take_notices(),
    })
}

type Held = (Arc<Session>, OwnedMutexGuard<Option<PageHandle>>);

impl BrowserManager {
    /// Limits for agent sessions and `run_actions` (tests lower them).
    pub fn with_session_limits(mut self, limits: SessionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The session's page, locked for one operation, with wall time checked and the idle
    /// timer touched.
    async fn enter(&self, id: &str) -> Result<Held, BrowserError> {
        let s = self.sessions.get(id)?;
        let g = s.page.clone().lock_owned().await;
        if g.is_none() {
            return Err(BrowserError::SessionNotFound);
        }
        lock(&s.budget).alive(&self.limits)?;
        s.touch();
        Ok((s, g))
    }

    /// Touches the idle timer; a page that reached a forbidden scheme closes the session.
    async fn leave<T>(
        &self,
        id: &str,
        (s, g): Held,
        r: Result<T, BrowserError>,
    ) -> Result<T, BrowserError> {
        s.touch();
        if let Some(why) = g.as_ref().and_then(|p| p.p().state.blocked()) {
            drop(g);
            let _ = self.sessions.close(id).await;
            return Err(BrowserError::Blocked(why));
        }
        r
    }

    pub async fn open_session(
        &self,
        url: &Url,
        profile: Option<&str>,
    ) -> Result<SessionInfo, BrowserError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BrowserError::Blocked(format!(
                "{} URLs are not allowed",
                url.scheme()
            )));
        }
        if lock(&self.sessions.map).len() >= self.inner.cfg.max_sessions {
            return Err(BrowserError::LimitReached("sessions"));
        }
        let page = self.open_page(profile).await.map_err(|e| match e {
            BrowserError::LimitReached(_) => BrowserError::LimitReached("sessions"),
            e => e,
        })?;
        let budget = Budget::new(&page);
        let timeout = Duration::from_secs(self.inner.cfg.render_timeout_secs);
        let opened = async {
            let out = page.navigate(url, timeout).await?;
            Ok::<_, BrowserError>((out, js(&page, "state", json!({})).await?, new_id()?))
        }
        .await;
        let (out, st, id) = match opened {
            Ok(x) => x,
            Err(e) => {
                page.close().await;
                return Err(e);
            }
        };
        let session = Arc::new(Session {
            page: Arc::new(tokio::sync::Mutex::new(Some(page))),
            budget: Mutex::new(budget),
            last: Mutex::new(Instant::now()),
        });
        lock(&self.sessions.map).insert(id.clone(), session);
        spawn_reaper(
            Arc::downgrade(&self.sessions),
            id.clone(),
            self.limits.clone(),
        );
        Ok(SessionInfo {
            id,
            url: out.final_url,
            title: title_of(&st),
        })
    }

    /// Visible interactive elements of the main frame with refs. Page-derived text:
    /// callers label it untrusted.
    pub async fn snapshot(&self, id: &str) -> Result<Snapshot, BrowserError> {
        let held = self.enter(id).await?;
        let page = held.1.as_ref().expect("checked in enter");
        let r = timed(js(page, "snapshot", json!({})))
            .await
            .map(|v| format_snapshot(&v));
        self.leave(id, held, r).await
    }

    pub async fn act(&self, id: &str, a: Action) -> Result<ActionOutcome, BrowserError> {
        let held = self.enter(id).await?;
        let page = held.1.as_ref().expect("checked in enter");
        let charged = lock(&held.0.budget).charge(page, &self.limits, may_navigate(&a));
        let r = match charged {
            // One 15 s deadline for the action and reading its outcome.
            Ok(()) => {
                timed(async {
                    let before = page.page_loads();
                    let started = perform(page, &a, &self.limits).await?;
                    lock(&held.0.budget).loaded(page, started, before);
                    outcome(page, before).await
                })
                .await
            }
            Err(e) => Err(e),
        };
        self.leave(id, held, r).await
    }

    pub async fn session_screenshot(
        &self,
        id: &str,
        full_page: bool,
    ) -> Result<Screenshot, BrowserError> {
        let held = self.enter(id).await?;
        let page = held.1.as_ref().expect("checked in enter");
        let r = timed(page.screenshot(full_page)).await;
        self.leave(id, held, r).await
    }

    /// The current DOM as markdown (Phase 1 `extract`). Never indexed or cached.
    pub async fn read(&self, id: &str) -> Result<ReadOutput, BrowserError> {
        let held = self.enter(id).await?;
        let page = held.1.as_ref().expect("checked in enter");
        let r =
            timed(async { Ok((page.html().await?, js(page, "state", json!({})).await?)) }).await;
        let r = match r {
            Ok((html, st)) => {
                let url = parse_url(&st["url"]);
                let base = url.clone();
                let ex = tokio::task::spawn_blocking(move || crate::extract::extract(&html, &base))
                    .await
                    .map_err(|_| BrowserError::Cdp("extraction failed".into()));
                ex.map(|ex| ReadOutput {
                    title: if ex.title.is_empty() {
                        title_of(&st)
                    } else {
                        ex.title
                    },
                    url,
                    markdown: ex.markdown,
                    fetched_at: crate::fetch::now_secs(),
                })
            }
            Err(e) => Err(e),
        };
        self.leave(id, held, r).await
    }

    /// The current page's URL and raw HTML, unparsed. Callers extract it through the
    /// worker pool, so page HTML is never parsed in this process.
    pub async fn read_html(&self, id: &str) -> Result<(Url, String), BrowserError> {
        let held = self.enter(id).await?;
        let page = held.1.as_ref().expect("checked in enter");
        let r = timed(async {
            let html = page.html().await?;
            let st = js(page, "state", json!({})).await?;
            Ok((parse_url(&st["url"]), html))
        })
        .await;
        self.leave(id, held, r).await
    }

    /// Closes the page and its context and releases the profile.
    pub async fn close_session(&self, id: &str) -> Result<(), BrowserError> {
        self.sessions.close(id).await
    }

    /// Firecrawl-style actions on a rendered page, under the same checks and limits as
    /// `act` (counted per call). `Write` types into the focused element under the `Type`
    /// rules; `Scrape` returns the rendered HTML.
    pub async fn run_actions(
        &self,
        page: &PageHandle,
        actions: &[PageAction],
    ) -> Result<Vec<ActionResult>, BrowserError> {
        let l = &self.limits;
        let mut budget = Budget::new(page);
        let mut out = Vec::with_capacity(actions.len());
        for a in actions {
            let act = match a {
                PageAction::Wait(w) => Some(Action::Wait(w.clone())),
                PageAction::Click(t) => Some(Action::Click(t.clone())),
                PageAction::Press(k) => Some(Action::Press(k.clone())),
                PageAction::Scroll { down, target } => Some(Action::Scroll {
                    down: *down,
                    target: target.clone(),
                }),
                PageAction::Write(_) | PageAction::Screenshot { .. } | PageAction::Scrape => None,
            };
            budget.charge(page, l, act.as_ref().is_some_and(may_navigate))?;
            let before = page.page_loads();
            let res = timed(async {
                Ok(match (a, &act) {
                    (_, Some(act)) => (ActionResult::Done, perform(page, act, l).await?),
                    (PageAction::Write(text), _) => (
                        ActionResult::Done,
                        type_text(page, None, text, false, l).await?,
                    ),
                    (PageAction::Screenshot { full_page }, _) => (
                        ActionResult::Screenshot(page.screenshot(*full_page).await?),
                        false,
                    ),
                    _ => (ActionResult::Scrape(page.html().await?), false),
                })
            })
            .await;
            // A frame that reached a forbidden scheme ends the run, whatever the action said.
            page.p().check()?;
            let (r, started) = res?;
            budget.loaded(page, started, before);
            out.push(r);
        }
        Ok(out)
    }
}
