//! The native tick clock driving a real client kernel through post, run and take, against the
//! `tick-counter` conformance fixture (interval tick `beat` + emit, `frameTick`, state-guarded
//! `guardedTick`, and a `Listener` that hears `Ticker.BEAT`).

use crate::kernel_c_api::{
    orbital_kernel_destroy, orbital_kernel_free_string, orbital_kernel_init, orbital_kernel_post,
    orbital_kernel_run, orbital_kernel_take, OrbitalKernelHandle,
};
use serde_json::Value;
use std::cell::Cell;
use std::ffi::{CStr, CString};

fn fixture(slug: &str) -> String {
    crate::resolved_fixture(slug)
}

struct Kernel {
    handle: *mut OrbitalKernelHandle,
    now_ms: Cell<u64>,
}

// SAFETY: the port serializes every call.
unsafe impl Send for Kernel {}
unsafe impl Sync for Kernel {}

impl Kernel {
    fn new(schema_json: &str) -> Self {
        let schema = CString::new(schema_json).unwrap();
        let client = CString::new("test-client").unwrap();
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr(), c"whole".as_ptr()) };
        assert!(!handle.is_null(), "kernel init: {}", unsafe { CStr::from_ptr(crate::kernel_c_api::orbital_kernel_init_error()) }.to_string_lossy());
        let kernel = Self { handle, now_ms: Cell::new(0) };
        kernel.send(serde_json::json!({ "kind": "registered", "answer": { "kind": "answered", "status": 404, "body": "" } }));
        kernel
    }

    /// Posts `message`, runs at the current instant and answers every out the port took, with the input's number.
    fn send(&self, message: Value) -> (i64, Vec<Value>) {
        let text = CString::new(message.to_string()).unwrap();
        let input = unsafe { orbital_kernel_post(self.handle, text.as_ptr()) };
        assert!(input >= 0, "post refused: {message}");
        unsafe { orbital_kernel_run(self.handle, self.now_ms.get()) };
        let raw = unsafe { orbital_kernel_take(self.handle) };
        assert!(!raw.is_null(), "take");
        let outs = serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap()).unwrap();
        unsafe { orbital_kernel_free_string(raw) };
        (input, outs)
    }

    /// The input's `local` responses, or its `failed` out alone; `None` when it painted nothing.
    fn responses_of(input: i64, outs: &[Value]) -> Option<Vec<Value>> {
        let of_input = |o: &&Value| o["input"].as_i64() == Some(input);
        if let Some(failed) = outs.iter().filter(of_input).find(|o| o["kind"] == "failed") {
            return Some(vec![failed.clone()]);
        }
        outs.iter()
            .filter(of_input)
            .find(|o| o["kind"] == "local")
            .map(|local| local["responses"].as_array().unwrap().clone())
    }

    /// The frame's response as `response`, then one `{ "response" }` per tick dispatch as `dispatches`, and the legs
    /// the port posted as `posts`; `Null` when nothing fired.
    fn frame(&self, now_ms: u64) -> Value {
        self.now_ms.set(now_ms);
        let (input, outs) = self.send(serde_json::json!({ "kind": "wake", "picture": true }));
        match Self::responses_of(input, &outs) {
            Some(responses) if !responses.is_empty() => serde_json::json!({
                "response": responses[0],
                "dispatches": responses[1..].iter().map(|r| serde_json::json!({ "response": r })).collect::<Vec<_>>(),
                "posts": Self::posts(&outs),
            }),
            _ => Value::Null,
        }
    }

    fn posts(outs: &[Value]) -> Vec<Value> {
        outs.iter().filter(|o| o["kind"] == "post").cloned().collect()
    }

    /// The page's mount: a trait no page holds never ticks (EXEC-TICK-6).
    fn enter(&self, traits: &[&str]) {
        self.send(serde_json::json!({ "kind": "enter", "mountKey": "page", "traits": traits }));
    }

    fn dispatch(&self, trait_name: &str, event: &str) -> Value {
        let (input, outs) = self.send(serde_json::json!({ "kind": "dispatch", "trait": trait_name, "event": event }));
        Self::responses_of(input, &outs).and_then(|r| r.into_iter().next()).unwrap_or(Value::Null)
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        unsafe { orbital_kernel_destroy(self.handle) };
    }
}

/// Whether the frame's response writes `trait_name.name`: each fixture tick writes a field of its own.
fn wrote(frame: &Value, trait_name: &str, name: &str) -> bool {
    written(&frame["response"], trait_name, name).is_some()
}

/// The value `response`'s frame delta writes to `frame_name.name`, if it does.
fn written(response: &Value, frame_name: &str, name: &str) -> Option<Value> {
    response["frames"]["ops"]
        .as_array()?
        .iter()
        .find_map(|op| match op[0].as_str()? {
            "set" => op[1].get(frame_name)?.get(name).cloned(),
            "put" if op[1] == frame_name => op[2].get(name).cloned(),
            _ => None,
        })
}

fn field(frame: &Value, trait_name: &str, name: &str) -> f64 {
    written(&frame["response"], trait_name, name)
        .and_then(|v| v.as_f64())
        .unwrap_or_else(|| panic!("{trait_name}.{name} missing: {frame}"))
}

fn booted() -> Kernel {
    let kernel = Kernel::new(&fixture("tick-counter"));
    kernel.enter(&["Ticker", "Listener"]);
    kernel.dispatch("Ticker", "INIT");
    kernel.dispatch("Listener", "INIT");
    kernel
}

#[test]
fn an_interval_tick_fires_once_per_elapsed_interval_and_never_twice_in_one_pass() {
    let kernel = booted();
    kernel.frame(0);
    let early = kernel.frame(999);
    assert!(
        !wrote(&early, "Ticker", "beats"),
        "control: 999ms is not a beat: {early}"
    );
    let due = kernel.frame(1000);
    assert_eq!(field(&due, "Ticker", "beats"), 1.0, "one beat, not two: {due}");
    let same_pass = kernel.frame(1000);
    assert!(
        !wrote(&same_pass, "Ticker", "beats"),
        "a second pass at the same instant is not a second beat: {same_pass}"
    );
}

#[test]
fn a_long_gap_fires_the_interval_tick_once_not_once_per_missed_beat() {
    let kernel = booted();
    kernel.frame(0);
    let gap = kernel.frame(10_500);
    assert_eq!(field(&gap, "Ticker", "beats"), 1.0, "{gap}");
}

#[test]
fn a_frame_row_carries_only_the_fields_the_passs_ticks_wrote() {
    let kernel = booted();
    kernel.frame(0);
    let frame = kernel.frame(16);
    assert!(
        written(&frame["response"], "Ticker", "frames").is_some_and(|v| v.is_number()),
        "{frame}"
    );
    assert!(
        written(&frame["response"], "Ticker", "beats").is_none(),
        "beats was written by no tick in this pass: {frame}"
    );
}

#[test]
fn control_a_pass_that_fires_the_interval_tick_carries_beats_too() {
    let kernel = booted();
    kernel.frame(0);
    let frame = kernel.frame(1000);
    assert!(
        written(&frame["response"], "Ticker", "beats").is_some_and(|v| v.is_number()),
        "{frame}"
    );
}

#[test]
fn a_frame_tick_fires_on_every_pass_including_the_first() {
    let kernel = booted();
    for (pass, now) in [0u64, 16, 33].into_iter().enumerate() {
        let frame = kernel.frame(now);
        assert_eq!(
            field(&frame, "Ticker", "frames"),
            pass as f64 + 1.0,
            "{frame}"
        );
    }
}

#[test]
fn a_state_guarded_tick_stops_after_the_transition_out_and_resumes_on_the_way_back() {
    let kernel = booted();
    kernel.frame(0);
    let before = kernel.frame(1000);
    assert!(
        wrote(&before, "Ticker", "guarded"),
        "control: runs in `running`: {before}"
    );

    kernel.dispatch("Ticker", "STOP");
    let stopped = kernel.frame(2000);
    assert!(
        !wrote(&stopped, "Ticker", "guarded"),
        "stopped: the guard blocks the tick: {stopped}"
    );
    assert!(
        wrote(&stopped, "Ticker", "beats"),
        "an unguarded tick keeps running: {stopped}"
    );

    kernel.dispatch("Ticker", "RESUME");
    let resumed = kernel.frame(3000);
    assert!(
        wrote(&resumed, "Ticker", "guarded"),
        "{resumed}"
    );
}

#[test]
fn pause_stops_the_clock_and_resume_does_not_burst_the_paused_span() {
    let kernel = booted();
    kernel.frame(0);
    kernel.send(serde_json::json!({ "kind": "views", "frames": false, "feed": false }));
    assert!(
        kernel.frame(5000).is_null(),
        "paused: even the frame tick is silent"
    );
    kernel.send(serde_json::json!({ "kind": "views", "frames": true, "feed": false }));
    let first = kernel.frame(60_000);
    assert!(
        !wrote(&first, "Ticker", "beats"),
        "resume re-captures the timestamp, the 55s pause is not a beat: {first}"
    );
    let next = kernel.frame(61_000);
    assert!(
        wrote(&next, "Ticker", "beats"),
        "cadence resumes: {next}"
    );
}

#[test]
fn resume_without_a_pause_leaves_the_phase_alone() {
    let kernel = booted();
    kernel.frame(0);
    kernel.frame(400);
    kernel.send(serde_json::json!({ "kind": "views", "frames": true, "feed": false }));
    let frame = kernel.frame(1000);
    assert!(wrote(&frame, "Ticker", "beats"), "{frame}");
}

#[test]
fn one_frame_merges_every_due_tick_into_a_single_response() {
    let kernel = booted();
    kernel.frame(0);
    let frame = kernel.frame(1000);
    assert_eq!(field(&frame, "Ticker", "beats"), 1.0);
    assert_eq!(field(&frame, "Ticker", "frames"), 2.0);
    assert_eq!(field(&frame, "Ticker", "guarded"), 1.0);
    let renders = frame["response"]["clientEffectsByTrait"]
        .as_array()
        .expect("beat's render-ui is a client effect");
    assert_eq!(renders.len(), 1, "{frame}");
    assert_eq!(renders[0]["effect"][0], "render-ui", "{frame}");
}

#[test]
fn a_tick_emit_cascades_to_its_listener_through_the_dispatch_path() {
    let kernel = booted();
    kernel.frame(0);
    let frame = kernel.frame(1000);
    let dispatches = frame["dispatches"].as_array().expect("dispatches");
    assert_eq!(dispatches.len(), 1, "one emit, one cascade: {frame}");
    assert_eq!(
        written(&dispatches[0]["response"], "Listener", "heard").and_then(|v| v.as_f64()),
        Some(1.0),
        "the listener heard Ticker.BEAT: {frame}"
    );
    assert!(
        frame["posts"].as_array().unwrap().is_empty(),
        "local traits: no server leg: {frame}"
    );
    assert!(
        dispatches[0]["response"]["guardFailed"].is_null(),
        "the emitter is not re-run as a seed for its own emit: {frame}"
    );
    assert!(
        dispatches[0]["response"]["states"]["Ticker"].is_null(),
        "the emitter is not an outcome of its own emit: {frame}"
    );
    assert!(
        dispatches[0]["response"]["clientEffectsByTrait"].is_null(),
        "no repaint of the emitter's last render: {frame}"
    );

    let quiet = kernel.frame(1100);
    assert!(
        quiet["dispatches"].as_array().is_none_or(|d| d.is_empty()),
        "control: no beat, no emit, no cascade: {quiet}"
    );
}

fn persisting_listener_schema() -> String {
    serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "beats", "type": "number" }
            ] },
            "traits": [
                {
                    "name": "Ticker", "linkedEntity": "Note", "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "running", "isInitial": true }],
                        "transitions": [{ "from": "running", "to": "running", "event": "INIT", "effects": [] }]
                    },
                    "ticks": [
                        { "name": "beat", "interval": 100,
                          "effects": [["emit", "BEAT", { "n": 1 }]] },
                        { "name": "saver", "interval": 100,
                          "effects": [["persist", "create", "Note", { "beats": 3 }]] }
                    ]
                },
                {
                    "name": "Persistor", "linkedEntity": "Note",
                    "listens": [{ "event": "BEAT", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Ticker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE",
                            "effects": [["persist", "create", "Note", { "beats": "@payload.n" }]] }]
                    }
                }
            ]
        }]
    })
    .to_string()
}

#[test]
fn a_listeners_server_work_rides_a_tick_stamped_leg_and_the_ticks_own_is_dropped() {
    let kernel = Kernel::new(&persisting_listener_schema());
    kernel.enter(&["Ticker", "Persistor"]);
    kernel.dispatch("Ticker", "INIT");
    kernel.frame(0);
    let frame = kernel.frame(100);
    let dispatches = frame["dispatches"].as_array().expect("dispatches");
    assert_eq!(dispatches.len(), 1, "{frame}");
    let legs = frame["posts"].as_array().unwrap();
    assert_eq!(
        legs.len(),
        1,
        "the listener's leg alone: the saver tick's own persist has no event to replay under: {frame}"
    );
    assert_eq!(
        legs[0]["orbital"], "Main",
        "the leg names the route it posts to: {frame}"
    );
    let leg = &legs[0]["leg"];
    assert_eq!(leg["event"], "DO_CREATE", "{frame}");
    assert_eq!(
        leg["tick"], "beat",
        "the leg carries the tick stamp: {frame}"
    );
    assert_eq!(leg["targetTrait"], "Persistor");

    let (_, outs) = kernel.send(serde_json::json!({ "kind": "dispatch", "trait": "Ticker", "event": "INIT" }));
    assert!(
        Kernel::posts(&outs).is_empty(),
        "control: the tick's own discarded effect did not leak onto the next dispatch: {outs:?}"
    );
}

fn painted_by(frame: &Value, trait_name: &str) -> Vec<f64> {
    frame["response"]["clientEffectsByTrait"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["traitName"] == trait_name)
        .filter_map(|e| e["effect"][2]["value"].as_f64())
        .collect()
}

#[test]
fn a_frame_whose_tick_writes_a_shared_entity_repaints_the_bound_sibling_and_not_the_other() {
    let kernel = Kernel::new(&fixture("entity-rerender"));
    kernel.enter(&["Mover", "ScoreBoard", "Caption"]);
    for t in ["Mover", "ScoreBoard", "Caption"] {
        kernel.dispatch(t, "INIT");
    }
    kernel.frame(0);
    let frame = kernel.frame(1000);
    assert!(wrote(&frame, "$shared::Arena", "score"), "the step tick wrote the shared score: {frame}");
    assert_eq!(painted_by(&frame, "ScoreBoard"), vec![1.0], "{frame}");
    assert!(
        frame["response"]["clientEffectsByTrait"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|e| e["traitName"] != "Caption"),
        "control: the sibling that reads no entity is not repainted: {frame}"
    );
}

fn two_tick_schema(writer_first: bool) -> String {
    let render = |content: &str| serde_json::json!(["render-ui", "hud", { "type": "typography", "content": content }]);
    let tick = |name: &str, effects: serde_json::Value| serde_json::json!({ "name": name, "interval": 100, "effects": effects });
    let emitter = serde_json::json!({
        "name": "Emitter", "linkedEntity": "Board", "dispatch": "client",
        "ticks": [tick("announce", serde_json::json!([["emit", "ANNOUNCED", {}]]))],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] }
    });
    let writer = serde_json::json!({
        "name": "Writer", "linkedEntity": "Board", "dispatch": "client",
        "ticks": [tick("bump", serde_json::json!([["set", "@entity.score", ["+", "@entity.score", 1]]]))],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] }
    });
    let hud = serde_json::json!({
        "name": "Hud", "linkedEntity": "Board", "dispatch": "client",
        "listens": [{ "event": "ANNOUNCED", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Emitter" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT" },
            { "from": "idle", "to": "idle", "event": "SHOW", "effects": [render("@entity.score")] }
        ] }
    });
    let traits = if writer_first {
        vec![writer, emitter, hud]
    } else {
        vec![emitter, writer, hud]
    };
    serde_json::json!({
        "name": "order",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Board", "shared": true, "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "score", "type": "number", "default": 0 }] },
            "traits": traits
        }]
    })
    .to_string()
}

/// What a host that folds `response` first and then each dispatch in order ends up showing
/// in `trait`'s `slot`.
fn host_shows(frame: &Value, trait_name: &str, slot: &str) -> Option<f64> {
    let mut shown = None;
    let mut fold = |response: &Value| {
        for e in response["clientEffectsByTrait"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if e["traitName"] == trait_name && e["effect"][1] == slot {
                shown = e["effect"][2]["content"].as_f64();
            }
        }
    };
    fold(&frame["response"]);
    for d in frame["dispatches"].as_array().into_iter().flatten() {
        fold(&d["response"]);
    }
    shown
}

/// What the frame's dispatches render for `trait_name`, in order.
fn dispatch_shows(frame: &Value, trait_name: &str) -> Vec<f64> {
    frame["dispatches"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|d| d["response"]["clientEffectsByTrait"].as_array().cloned().unwrap_or_default())
        .filter(|e| e["traitName"] == trait_name)
        .filter_map(|e| e["effect"][2]["content"].as_f64())
        .collect()
}

fn two_tick_frame(writer_first: bool) -> Value {
    let kernel = Kernel::new(&two_tick_schema(writer_first));
    kernel.enter(&["Emitter", "Writer", "Hud"]);
    for t in ["Emitter", "Writer", "Hud"] {
        kernel.dispatch(t, "INIT");
    }
    kernel.frame(0);
    kernel.frame(100)
}

#[test]
fn a_later_ticks_repaint_wins_over_an_earlier_ticks_dispatch_render_of_the_same_slot() {
    let frame = two_tick_frame(false);
    assert!(
        dispatch_shows(&frame, "Hud").is_empty(),
        "announce ran before bump, so bump's repaint replaced the dispatch render: {frame}"
    );
    assert_eq!(host_shows(&frame, "Hud", "hud"), Some(1.0), "{frame}");
}

#[test]
fn control_an_earlier_ticks_write_leaves_the_later_dispatch_render_standing() {
    let frame = two_tick_frame(true);
    assert_eq!(dispatch_shows(&frame, "Hud"), vec![1.0], "bump ran before announce: {frame}");
    assert_eq!(host_shows(&frame, "Hud", "hud"), Some(1.0), "{frame}");
    assert!(
        frame["dispatches"][0]["response"]["clientEffectsByTrait"]
            .as_array()
            .is_some_and(|e| e.iter().any(|e| e["traitName"] == "Hud")),
        "the newer dispatch render is not stripped: {frame}"
    );
}

fn visible_schema() -> String {
    let tick = |name: &str, visible: bool| {
        serde_json::json!({
            "name": name, "linkedEntity": "E", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
            "ticks": [{ "name": "beat", "interval": "frame", "whileVisible": visible, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }]
        })
    };
    serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [tick("V", true), tick("P", false)]
        }]
    })
    .to_string()
}

/// The traits whose tick wrote `n` in the frame: each trait's tick writes its own row.
fn fired_traits(frame: &Value) -> Vec<String> {
    ["P", "V"].into_iter().filter(|t| wrote(frame, t, "n")).map(str::to_string).collect()
}

fn on_screen(kernel: &Kernel, trait_name: &str, value: bool) {
    kernel.send(serde_json::json!({ "kind": "shown", "trait": trait_name, "output": if value { "onScreen" } else { "offScreen" } }));
}

#[test]
fn a_visible_tick_is_skipped_once_the_native_host_reports_its_trait_off_screen() {
    let kernel = Kernel::new(&visible_schema());
    kernel.enter(&["V", "P"]);
    on_screen(&kernel, "V", false);
    on_screen(&kernel, "P", false);
    let mut names = fired_traits(&kernel.frame(0));
    names.sort();
    assert_eq!(
        names,
        ["P"],
        "EXEC-TICK-4: only the plain tick fires off screen"
    );
    on_screen(&kernel, "V", true);
    let mut names = fired_traits(&kernel.frame(1));
    names.sort();
    assert_eq!(names, ["P", "V"], "back on screen it resumes");
}

#[test]
fn control_a_visible_tick_the_native_host_never_reported_fires() {
    let kernel = Kernel::new(&visible_schema());
    kernel.enter(&["V", "P"]);
    let mut names = fired_traits(&kernel.frame(0));
    names.sort();
    assert_eq!(names, ["P", "V"]);
}

#[test]
fn the_schedule_read_over_the_c_abi_is_the_record_the_kernel_followed() {
    use orbital_core::runtime::kernel::schedule::Schedule;
    let kernel = Kernel::new(&fixture("tick-counter"));
    kernel.enter(&["Ticker", "Listener"]);
    let schedule = Schedule::new();
    schedule.run_free();
    unsafe { &*kernel.handle }.embedded().kernel().follow_schedule(schedule.clone(), "program");
    kernel.frame(1_000);
    let raw = unsafe { crate::kernel_c_api::orbital_kernel_schedule(kernel.handle) };
    assert!(!raw.is_null(), "schedule");
    let read: Value = serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap()).unwrap();
    unsafe { orbital_kernel_free_string(raw) };
    assert_eq!(read, serde_json::to_value(schedule.recorded()).unwrap());
}
