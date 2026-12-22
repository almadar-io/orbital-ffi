//! P-058 W19b-6: the host twin (`orbital-integration-tests/fixtures/host-twins/process-model.twin.json`) played through
//! the ffi C API, as the phone bridges wrap it. The C API is the client role (`ClientPort`): a viewer's mount and
//! dispatch are `ClientIn` posts to a handle whose client id is the viewer, and the legs the handle asks the host to post
//! (`ClientOut::Post`) go to an `EmbeddedServer` standing for the phone's network. Boot, the host's own dispatch, wake and
//! end-session are the server's own steps, as they are on the phone's host. The schedule compared is the one the server
//! kernel recorded (a client handle follows none, so `orbital_kernel_schedule` reads `[]` on it). Each step's expect is
//! compared exactly, key by key, as `orbital-integration-tests/tests/it/host_twins.rs` compares it; a difference is a
//! host defect (CLAUDE.md rule 8), never the scenario's.

use orbital_core::effects::response::{EventRequest, EventResponse};
use orbital_core::effects::{ClientEffect, RunTick};
use orbital_core::embed::{EmbeddedServer, ServerProgress, ServerRefusal};
use orbital_core::runtime::kernel::schedule::RecordedMessage;
use orbital_core::runtime::DispatchClock;
use orbital_core::Value;
use orbital_ffi::kernel_c_api::*;
use serde_json::{json, Map, Value as Json};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

fn twins() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../orbital-integration-tests/fixtures/host-twins")
}

fn twin(file: &str) -> Json {
    serde_json::from_str(&std::fs::read_to_string(twins().join(file)).unwrap()).unwrap()
}

fn json_of(value: &Value) -> Json {
    orbital_core::json_value::value_to_json(value)
}

struct Reported {
    moved: Json,
    emitted: Json,
    rendered: Json,
    states: Json,
}

fn reported_responses(responses: &[EventResponse]) -> Reported {
    let (mut moved, mut emitted, mut rendered, mut states) = (Vec::new(), Vec::new(), Vec::new(), Map::new());
    for response in responses {
        for hop in response.transitions.iter().flatten() {
            moved.push(json!({ "trait": hop.trait_name, "event": hop.event, "from": hop.from, "to": hop.to,
                "fired": true, "owner": hop.owner, "crossing": hop.crossing }));
            states.insert(hop.trait_name.clone(), json!(hop.to));
        }
        for event in &response.emitted_events {
            emitted.push(json!({ "event": event.event, "payload": event.payload.as_ref().map_or(Json::Null, json_of) }));
        }
        for effect in response.client_effects_by_trait.iter().flatten() {
            if let ClientEffect::RenderUi { slot, config } = &effect.effect {
                rendered.push(json!({ "slot": slot, "trait": effect.trait_name, "content": config.as_ref().map_or(Json::Null, json_of) }));
            }
        }
    }
    Reported { moved: Json::Array(moved), emitted: Json::Array(emitted), rendered: Json::Array(rendered), states: Json::Object(states) }
}

fn cstring(text: &str) -> CString {
    CString::new(text).unwrap()
}

/// One viewer's kernel handle, driven only through the C functions.
struct Phone {
    handle: *mut OrbitalKernelHandle,
}

impl Phone {
    fn open(schema_json: &str, viewer: &str) -> Self {
        let (schema, client) = (cstring(schema_json), cstring(viewer));
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr()) };
        assert!(!handle.is_null(), "{viewer}'s kernel did not init");
        let phone = Self { handle };
        let registered = json!({ "kind": "registered", "answer": { "kind": "answered", "status": 200, "body": json!({ "topology": "stateful" }).to_string() } });
        assert!(phone.post(&registered) >= 0, "{viewer}'s register answer was refused");
        phone
    }

    fn post(&self, message: &Json) -> i64 {
        unsafe { orbital_kernel_post(self.handle, cstring(&message.to_string()).as_ptr()) }
    }

    fn take(&self, now_ms: u64) -> Vec<Json> {
        unsafe { orbital_kernel_run(self.handle, now_ms) };
        let raw = unsafe { orbital_kernel_take(self.handle) };
        assert!(!raw.is_null(), "take");
        let outs = serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap()).unwrap();
        unsafe { orbital_kernel_free_string(raw) };
        outs
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        unsafe { orbital_kernel_destroy(self.handle) };
    }
}

struct Played {
    schema_json: String,
    server: EmbeddedServer,
    phones: HashMap<String, Phone>,
    seen: usize,
    now: Arc<AtomicU64>,
    live: HashMap<String, u64>,
}

/// What the server answered the legs of one step.
#[derive(Default)]
struct Answers {
    responses: Vec<EventResponse>,
    refusal: Option<ServerRefusal>,
}

impl Answers {
    fn absorb(&mut self, ran: Vec<Result<EventResponse, ServerRefusal>>) {
        for answer in ran {
            match answer {
                Ok(response) => self.responses.push(response),
                Err(error) => self.refusal = Some(error),
            }
        }
    }
}

impl Played {
    fn answered(&self, progress: Result<ServerProgress, ServerRefusal>) -> Result<EventResponse, ServerRefusal> {
        match progress? {
            ServerProgress::Done(response) => Ok(response),
            ServerProgress::Await { requests, .. } => panic!("the twin program asks the host for {requests:?}"),
            ServerProgress::Queued { ticket } => {
                let deadline = Instant::now() + BOUND;
                loop {
                    match self.server.next() {
                        Some((answered, progress)) if answered == ticket => return self.answered(progress),
                        Some(_) => {}
                        None => {
                            assert!(Instant::now() < deadline, "queued request {ticket} was never answered");
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            }
        }
    }

    fn start(&self, orbital: &str, request: EventRequest) -> Result<EventResponse, ServerRefusal> {
        self.answered(self.server.start(orbital, request))
    }

    fn orbital_of(&self, trait_name: &str) -> String {
        self.server.kernel().orbital_of_trait(trait_name).unwrap_or_else(|| panic!("no orbital declares {trait_name}"))
    }

    /// Post `message` to `viewer`'s kernel and answer every leg it asks the host to post, until it asks no more. The
    /// server's answers are what the viewer's legs did.
    fn phone_step(&mut self, viewer: &str, message: Json) -> Answers {
        let now = self.now.load(Ordering::SeqCst);
        if !self.phones.contains_key(viewer) {
            self.phones.insert(viewer.to_string(), Phone::open(&self.schema_json, viewer));
        }
        let input = self.phones[viewer].post(&message);
        assert!(input >= 0, "{viewer}'s kernel refused {message}");
        let mut answers = Answers::default();
        loop {
            let outs = self.phones[viewer].take(now);
            let mut asked = false;
            for out in outs {
                match out["kind"].as_str().unwrap() {
                    "post" => {
                        asked = true;
                        let request: EventRequest = serde_json::from_value(out["leg"].clone()).expect("a leg reads as the request it is");
                        let answer = match self.start(out["orbital"].as_str().unwrap(), request) {
                            Ok(response) => {
                                let body = serde_json::to_string(&response).unwrap();
                                answers.responses.push(response);
                                json!({ "kind": "answered", "status": 200, "body": body })
                            }
                            Err(refusal) => {
                                let body = json!({ "code": refusal.code, "error": refusal.message }).to_string();
                                let status = refusal.status;
                                answers.refusal = Some(refusal);
                                json!({ "kind": "answered", "status": status, "body": body })
                            }
                        };
                        let posted = self.phones[viewer].post(&json!({ "kind": "answer", "ask": out["ask"], "answer": answer }));
                        assert!(posted >= 0, "{viewer}'s kernel refused the answer of ask {}", out["ask"]);
                    }
                    "failed" if out["input"].as_i64() == Some(input) && answers.refusal.is_none() => {
                        panic!("{viewer}'s kernel failed {message}: {}", out["message"]);
                    }
                    _ => {}
                }
            }
            if !asked {
                return answers;
            }
        }
    }

    fn fresh_entries(&mut self) -> Json {
        let recorded = self.server.recorded_schedule();
        let fresh: Vec<Json> = recorded[self.seen..]
            .iter()
            .map(|entry| {
                let mut spelled = serde_json::to_value(entry).unwrap();
                let fields = spelled.as_object_mut().unwrap();
                fields.remove("units");
                fields.remove("parked");
                spelled
            })
            .collect();
        self.seen = recorded.len();
        Json::Array(fresh)
    }

    fn step(&mut self, step: &Json) -> Map<String, Json> {
        let viewer = step["viewer"].as_str();
        let mut answers = Answers::default();
        match step["do"].as_str().unwrap() {
            "boot" => {
                let booted: Vec<Result<EventResponse, ServerRefusal>> = self
                    .server
                    .boot_requests(orbital_core::protocols::ProtocolSide::Server, None)
                    .into_iter()
                    .map(|(orbital, request)| self.start(&orbital, request))
                    .collect();
                let start = self.now.load(Ordering::SeqCst);
                assert!(self.server.tick_pass(start).is_empty(), "the tick timer's first pass only captures the clock");
                answers.absorb(booted);
            }
            "mount" => {
                let viewer = viewer.expect("a mount names its viewer");
                let route = step["route"].as_str().expect("a mount names its route");
                let stream = self.server.open_live_stream(viewer, None).expect("the viewer opens its live stream");
                self.live.insert(viewer.to_string(), stream);
                answers = self.phone_step(viewer, json!({ "kind": "navigate", "path": route }));
            }
            "dispatch" => match viewer {
                Some(viewer) => {
                    let message = json!({ "kind": "dispatch", "trait": step["trait"], "event": step["event"], "payload": step["payload"] });
                    answers = self.phone_step(viewer, message);
                }
                None => {
                    let trait_name = step["trait"].as_str().unwrap();
                    let request = EventRequest {
                        event: step["event"].as_str().unwrap().to_string(),
                        payload: Some(serde_json::from_value(step["payload"].clone()).unwrap()),
                        target_trait: Some(trait_name.to_string()),
                        ..Default::default()
                    };
                    let ran = vec![self.start(&self.orbital_of(trait_name), request)];
                    answers.absorb(ran);
                }
            },
            "wake" => {
                let at = step["at"].as_u64().expect("a wake names its instant");
                self.now.store(at, Ordering::SeqCst);
                let mut ran = Vec::new();
                for (orbital, ticks) in self.server.wake(at).ticks {
                    for fired in ticks {
                        let request = EventRequest {
                            event: orbital_core::tick_event_key(&fired.tick),
                            run_tick: Some(RunTick { trait_name: fired.trait_name.clone(), tick: fired.tick }),
                            target_trait: Some(fired.trait_name),
                            ..Default::default()
                        };
                        ran.push(self.start(&orbital, request));
                    }
                }
                answers.absorb(ran);
            }
            "endSession" => {
                let viewer = viewer.expect("an end names its viewer");
                assert!(self.server.close_live_stream(self.live.remove(viewer).expect("the viewer's live stream is open")));
                let deadline = Instant::now() + BOUND;
                let ended = |played: &Self| played.server.recorded_schedule()[played.seen..].iter().any(|e| e.message == RecordedMessage::EndSession && e.key.as_deref() == Some(viewer));
                while !self.server.kernel().session_ended(viewer) || !ended(self) {
                    assert!(Instant::now() < deadline, "{viewer}'s session never ended");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            other => panic!("no runner for step `{other}`"),
        }
        let reported = reported_responses(&answers.responses);
        let now = self.now.load(Ordering::SeqCst);
        let mut actual = Map::new();
        if let Some(refusal) = answers.refusal {
            eprintln!("{} refused: {} {}", step["do"], refusal.code, refusal.message);
            actual.insert("refusal".into(), json!({ "code": refusal.code, "status": refusal.status }));
        }
        actual.insert("outcomes".into(), reported.moved);
        actual.insert("emitted".into(), reported.emitted);
        actual.insert("rendered".into(), reported.rendered);
        if step["expect"].get("states").is_some() || !reported.states.as_object().unwrap().is_empty() {
            actual.insert("states".into(), reported.states);
        }
        if step["expect"].get("nextWakeAt").is_some() {
            actual.insert("nextWakeAt".into(), json!(self.server.next_wake_in_ms(now).map(|ms| now + ms)));
        }
        actual.insert("schedule".into(), self.fresh_entries());
        actual
    }
}

fn play(twin: &Json) -> Vec<String> {
    let source = std::fs::read_to_string(twins().join(twin["program"].as_str().unwrap())).unwrap();
    let schema = orbital_lolo::parse_and_lower_str(&source).expect("the twin program lowers");
    let now = Arc::new(AtomicU64::new(twin["clock"]["start"].as_u64().unwrap()));
    let clock: DispatchClock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(Ordering::SeqCst) as f64)
    };
    let schema_json = serde_json::to_string(&schema).unwrap();
    let server = EmbeddedServer::with_clock(schema, clock).expect("the twin program registers");
    let schedule = orbital_core::runtime::kernel::schedule::Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    server.kernel().follow_schedule(schedule, "program");
    let mut played = Played { schema_json, server, phones: HashMap::new(), seen: 0, now, live: HashMap::new() };
    let mut differences = Vec::new();
    for (index, step) in twin["steps"].as_array().unwrap().iter().enumerate() {
        let actual = played.step(step);
        // The ffi C API is a client: where EXEC-DIST-19's client half differs from the server's answer, the twin says so.
        let mut expect = step.get("expectClient").unwrap_or(&step["expect"]).as_object().unwrap().clone();
        expect.remove("why");
        for key in expect.keys().chain(actual.keys()).collect::<std::collections::BTreeSet<_>>() {
            if expect.get(key) != actual.get(key) {
                differences.push(format!(
                    "{}/{index}/ffi {} `{key}`: expected {} got {}",
                    twin["id"].as_str().unwrap(),
                    step["do"].as_str().unwrap(),
                    expect.get(key).map_or("nothing".to_string(), Json::to_string),
                    actual.get(key).map_or("nothing".to_string(), Json::to_string)
                ));
            }
        }
    }
    differences
}

#[test]
fn the_process_model_twin_plays_through_the_ffi_c_api_as_recorded() {
    let differences = play(&twin("process-model.twin.json"));
    assert!(differences.is_empty(), "the ffi C API differs from the twin:\n{}", differences.join("\n"));
}

// Control: a twin expecting v2's count to reach 3 where the host reaches 2 is reported, naming the step and the key.
#[test]
fn control_a_twin_expecting_what_the_ffi_api_did_not_do_names_the_step() {
    let mut scenario = twin("process-model.twin.json");
    scenario["steps"][10]["expect"]["emitted"][0]["payload"]["n"] = json!(3);
    let differences = play(&scenario);
    assert!(differences.iter().any(|d| d.starts_with("process-model/10/ffi dispatch `emitted`")), "{differences:?}");
}
