//! Kernel C ABI: `orbital_core::embed::EmbeddedKernel` (the in-app client-role kernel) exposed
//! for the Swift/Kotlin bridges (`OrbitalKernelBridge.swift`/`.kt`) via an opaque handle + JSON
//! in/out. This module only marshals C strings; every decision is the embedded kernel's.
//!
//! No compiler runs on device: `orbital_kernel_init` takes an
//! ALREADY-RESOLVED schema JSON (what `orb compile` embeds as
//! `resolved_schema.json`, B6). Every function null-checks its pointer
//! arguments, catches panics (`catch_unwind`) and reports failure through the
//! handle's own `last_error` + a null/empty return — never a process abort.
//! `last_error` is a per-handle `Mutex<String>`, NOT thread-local: a UI
//! thread and a background reconcile thread share one handle.

use orbital_core::client::{ClientIn, ClientOut, ClientPort};
use orbital_core::embed::{parse_theme_mode, EmbeddedKernel};
use orbital_core::program_ref::{held_programs, ProgramDigest, ProgramRef};
use orbital_core::runtime::config::ProgramHalves;
use orbital_core::OrbitalSchema;
use std::sync::Arc;
use parking_lot::Mutex;
use serde::Serialize;
use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicI64, Ordering};

/// Strings `to_c_string` handed to a host and `orbital_kernel_free_string` has not yet taken back.
static OUTSTANDING_STRINGS: AtomicI64 = AtomicI64::new(0);
/// The content hash of a resolved program (hex), to open it by hash once `orbital_program_held` answers 1; null with the
/// reason in `orbital_kernel_init_error` when the program does not parse. Free with `orbital_kernel_free_string`.
///
/// # Safety
/// `resolved_schema_json` must be a valid null-terminated UTF-8 C string, or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_program_digest(resolved_schema_json: *const c_char) -> *mut c_char {
    let Some(text) = read_str(resolved_schema_json) else {
        set_init_error("resolved_schema_json is null/invalid utf-8");
        return ptr::null_mut();
    };
    let digest = orbital_core::json_value::program_from_json(text.as_bytes())
        .map_err(|e| format!("parse resolved schema: {e}"))
        .and_then(|schema| ProgramDigest::of(&schema).map_err(|e| e.to_string()));
    match digest {
        Ok(digest) => to_c_string(digest.to_hex()),
        Err(reason) => {
            set_init_error(&reason);
            ptr::null_mut()
        }
    }
}

/// 1 when this library holds the program with this hash (an earlier `orbital_kernel_init` opened it whole), 0 when it
/// does not, -1 when `digest` is null or not a program hash, with the reason in `orbital_kernel_init_error`.
///
/// # Safety
/// `digest` must be a valid null-terminated UTF-8 C string, or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_program_held(digest: *const c_char) -> i32 {
    let Some(digest) = read_str(digest).and_then(ProgramDigest::from_hex) else {
        set_init_error("program-digest: the argument is null or not a program hash");
        return -1;
    };
    i32::from(held_programs().get(&digest).is_some())
}

/// `orbital_kernel_init` for a program this library holds, named by its hash. A hash it does not hold returns null with
/// `program-not-held` in `orbital_kernel_init_error`: the host opens again with `orbital_kernel_init` and the whole program.
///
/// # Safety
/// Every argument must be a valid null-terminated UTF-8 C string, or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_init_held(digest: *const c_char, client_id: *const c_char, halves: *const c_char) -> *mut OrbitalKernelHandle {
    crate::platform_log::install();
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<OrbitalKernelHandle, InitError> {
        let digest = read_str(digest).ok_or(InitError::Argument("digest is null/invalid utf-8".to_string()))?;
        let client_id = read_str(client_id).ok_or(InitError::Argument("client_id is null/invalid utf-8".to_string()))?;
        let digest = ProgramDigest::from_hex(digest).ok_or_else(|| InitError::Argument(format!("program-digest: `{digest}` is not a program hash")))?;
        let schema = ProgramRef::Held(digest).resolve(held_programs()).map_err(|e| InitError::Argument(e.to_string()))?;
        let port = ClientPort::reading_lazy((*schema).clone(), client_id, None, read_halves(halves)?, orbital_core::runtime::config::HostScheduler::CallingThread)?;
        Ok(OrbitalKernelHandle { port, last_error: Mutex::new(String::new()), landed: LandedHook::default(), taken: Mutex::default() })
    }));
    match result {
        Ok(Ok(handle)) => {
            set_init_error("");
            Box::into_raw(Box::new(handle))
        }
        Ok(Err(error)) => {
            set_init_error(&error.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            set_init_error("orbital_kernel_init_held panicked");
            ptr::null_mut()
        }
    }
}

thread_local! {
    /// Why this thread's last open returned null: there is no handle to carry a `last_error`, and another thread's open
    /// never overwrites or clears it.
    static INIT_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Record why a bridge's init returned no handle before it reached `orbital_kernel_init`.
pub(crate) fn set_init_error(message: &str) {
    INIT_ERROR.with(|slot| *slot.borrow_mut() = message.to_string());
}

/// Opaque handle wrapping the client port and the kernel behind it. `last_error` is per-handle so two threads sharing
/// this pointer (the UI thread + a background reconcile thread) never race on a thread-local.
pub struct OrbitalKernelHandle {
    port: ClientPort,
    last_error: Mutex<String>,
    landed: LandedHook,
    /// Outputs drained from the port and not yet handed to the host as a string.
    taken: Mutex<Vec<ClientOut>>,
}

/// The host's wake, called under its own lock so that none is running or can start once the handle is destroyed.
#[derive(Clone, Default)]
struct LandedHook(Arc<Mutex<Option<Box<dyn Fn() + Send>>>>);

impl LandedHook {
    fn set(&self, told: Box<dyn Fn() + Send>) {
        *self.0.lock() = Some(told);
    }

    fn tell(&self) {
        if let Some(told) = self.0.lock().as_ref() {
            told();
        }
    }

    fn close(&self) {
        *self.0.lock() = None;
    }
}

impl OrbitalKernelHandle {
    /// Replace the host's wake; the one hook the kernel holds calls whatever is set now.
    pub(crate) fn wake_host_with(&self, told: Box<dyn Fn() + Send>) {
        self.landed.set(told);
        let hook = self.landed.clone();
        self.embedded().on_landed(Arc::new(move || hook.tell()));
    }

    pub(crate) fn embedded(&self) -> &EmbeddedKernel {
        self.port.kernel().embedded()
    }
}

fn set_error(handle: &OrbitalKernelHandle, msg: impl Into<String>) {
    *handle.last_error.lock() = msg.into();
}

/// Record why a bridge's call on `handle` answered nothing (a caught panic, an unreadable argument); a null handle has no channel to carry it.
///
/// # Safety
/// `handle` must be valid or null.
pub(crate) unsafe fn record_bridge_panic(handle: *mut OrbitalKernelHandle, message: &str) {
    if let Some(handle_ref) = handle.as_ref() {
        set_error(handle_ref, message);
    }
}

/// Read a `*const c_char` as `&str`, `None` for a null pointer or invalid UTF-8.
///
/// # Safety
/// `s` must be a valid null-terminated UTF-8 C string, or null.
unsafe fn read_str<'a>(s: *const c_char) -> Option<&'a str> {
    if s.is_null() {
        None
    } else {
        CStr::from_ptr(s).to_str().ok()
    }
}

fn to_c_string(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(cs) => {
            OUTSTANDING_STRINGS.fetch_add(1, Ordering::Relaxed);
            cs.into_raw()
        }
        Err(_) => ptr::null_mut(),
    }
}

fn json_error(handle: &OrbitalKernelHandle, msg: impl Into<String>) -> *mut c_char {
    let msg = msg.into();
    set_error(handle, msg.clone());
    to_c_string(serde_json::json!({ "error": msg }).to_string())
}

#[allow(clippy::disallowed_methods)] // the one door (P-086)
fn encode<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("serialize: {e}"))
}

fn to_json<T: Serialize>(handle: &OrbitalKernelHandle, value: &T) -> *mut c_char {
    match encode(value) {
        Ok(s) => to_c_string(s),
        Err(e) => json_error(handle, e),
    }
}

/// Everything `next` answers, after what an earlier call could not encode, as one JSON array; nothing drained is dropped
/// until that string exists.
fn hand_over<T: Serialize>(held: &Mutex<Vec<T>>, next: impl FnMut() -> Option<T>) -> Result<String, String> {
    let mut held = held.lock();
    held.extend(std::iter::from_fn(next));
    let text = encode(&*held)?;
    held.clear();
    Ok(text)
}

/// Why `orbital_kernel_init` returns no handle; the C boundary reports every kind as null.
#[derive(Debug)]
enum InitError {
    Argument(String),
    Entry(orbital_core::runtime::kernel::EntryError),
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Argument(message) => f.write_str(message),
            Self::Entry(error) => error.fmt(f),
        }
    }
}

impl From<orbital_core::runtime::kernel::EntryError> for InitError {
    fn from(error: orbital_core::runtime::kernel::EntryError) -> Self {
        Self::Entry(error)
    }
}

/// The program's halves as the host states them, `"whole"` or `"split"` (EXEC-TICK-3).
///
/// # Safety
/// `halves` must be a valid null-terminated UTF-8 C string, or null.
unsafe fn read_halves(halves: *const c_char) -> Result<ProgramHalves, InitError> {
    match read_str(halves) {
        Some("whole") => Ok(ProgramHalves::Whole),
        Some("split") => Ok(ProgramHalves::Split),
        Some(other) => Err(InitError::Argument(format!("halves: `{other}` is not \"whole\" or \"split\""))),
        None => Err(InitError::Argument("halves is null/invalid utf-8".to_string())),
    }
}

/// Create a kernel handle from an ALREADY-RESOLVED schema JSON (`orb compile`'s
/// `resolved_schema.json`), a client id and the program's halves. Every trait is indexed to its
/// owning orbital (see `TraitOwners`). Returns null (nothing to report through — no handle yet)
/// on a null/invalid argument or a schema that fails to parse/register.
///
/// # Safety
/// `resolved_schema_json`, `client_id` and `halves` must be valid null-terminated UTF-8
/// C strings, or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_init(
    resolved_schema_json: *const c_char,
    client_id: *const c_char,
    halves: *const c_char,
) -> *mut OrbitalKernelHandle {
    crate::platform_log::install();
    let result = catch_unwind(AssertUnwindSafe(
        || -> Result<OrbitalKernelHandle, InitError> {
            let schema_json = read_str(resolved_schema_json).ok_or(InitError::Argument(
                "resolved_schema_json is null/invalid utf-8".to_string(),
            ))?;
            let client_id = read_str(client_id).ok_or(InitError::Argument(
                "client_id is null/invalid utf-8".to_string(),
            ))?;
            let schema: OrbitalSchema = orbital_core::json_value::program_from_json(schema_json.as_bytes())
                .map_err(|e| InitError::Argument(format!("parse resolved schema: {e}")))?;
            let schema = Arc::new(schema);
            let port = ClientPort::reading_lazy((*schema).clone(), client_id, None, read_halves(halves)?, orbital_core::runtime::config::HostScheduler::CallingThread)?;
            held_programs().hold(schema).map_err(|e| InitError::Argument(e.to_string()))?;

            Ok(OrbitalKernelHandle {
                port,
                last_error: Mutex::new(String::new()),
                landed: LandedHook::default(),
                taken: Mutex::default(),
            })
        },
    ));

    match result {
        Ok(Ok(handle)) => {
            set_init_error("");
            Box::into_raw(Box::new(handle))
        }
        Ok(Err(error)) => {
            set_init_error(&error.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            set_init_error("orbital_kernel_init panicked");
            ptr::null_mut()
        }
    }
}

/// Why this thread's last `orbital_kernel_init`, `orbital_kernel_init_held`, `orbital_program_digest` or
/// `orbital_program_held` refused (empty after a successful open). Read it on the thread that made the call. Free with
/// `orbital_kernel_free_string`.
#[no_mangle]
pub extern "C" fn orbital_kernel_init_error() -> *mut c_char {
    to_c_string(INIT_ERROR.with(|slot| slot.borrow().clone()))
}

/// Install the language bundle a device app ships (`language.json`): a device has no `node_modules` to read the
/// operator table from. Null on success, else the error (free with `orbital_kernel_free_string`).
///
/// # Safety
/// `bundle` must be a valid NUL-terminated UTF-8 C string, or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_language_install(bundle: *const c_char) -> *mut c_char {
    crate::platform_log::install();
    let Some(bundle) = read_str(bundle) else {
        return to_c_string("language bundle is null/invalid utf-8".to_string());
    };
    match catch_unwind(|| orbital_core::language_data::install_language_bundle(bundle)) {
        Ok(Ok(())) => ptr::null_mut(),
        Ok(Err(error)) => to_c_string(format!("install language bundle: {error}")),
        Err(_) => to_c_string("install language bundle panicked".to_string()),
    }
}

/// Destroy a handle returned by `orbital_kernel_init`.
///
/// # Safety
/// `handle` must be a valid pointer from `orbital_kernel_init`, or null; must
/// not be used after this call.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_destroy(handle: *mut OrbitalKernelHandle) {
    if !handle.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let handle = Box::from_raw(handle);
            handle.landed.close();
        }));
    }
}

/// `told(context)` is called on a kernel worker thread when an answer lands, and on the host's own thread, inside
/// `orbital_kernel_post` or `orbital_kernel_run`, when a call moves the next wake earlier: the host only wakes its
/// driving thread and calls `orbital_kernel_run` there. `told` must not call into the kernel or wait on the host's
/// thread, and the host must hold no lock `told` takes while it calls a kernel door. A later call replaces the wake. `context` must stay valid until `orbital_kernel_destroy` returns; no call is made after that.
///
/// # Safety
/// `handle` must be valid or null; `told` must be safe to call from any thread with `context`.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_on_landed(
    handle: *mut OrbitalKernelHandle,
    told: extern "C" fn(*mut std::ffi::c_void),
    context: *mut std::ffi::c_void,
) {
    if handle.is_null() {
        return;
    }
    let handle_ref = &*handle;
    let context = context as usize;
    let registered = catch_unwind(AssertUnwindSafe(|| {
        handle_ref.wake_host_with(Box::new(move || told(context as *mut std::ffi::c_void)));
    }));
    if registered.is_err() {
        set_error(handle_ref, "panic during on_landed");
    }
}

/// Post one message into the client port (`ClientIn` JSON); nothing runs until `orbital_kernel_run`. Answers the
/// input's number, which every `ClientOut` it causes carries; `-1` on a null handle or an unreadable message, with
/// `last_error` set.
///
/// # Safety
/// `handle` must be valid; `message_json` a valid C string.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_post(handle: *mut OrbitalKernelHandle, message_json: *const c_char) -> i64 {
    if handle.is_null() {
        return -1;
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let text = read_str(message_json).ok_or("message_json is null/invalid utf-8")?;
        let message: ClientIn = orbital_core::json_value::from_json_str(text).map_err(|e| format!("parse message_json: {e}"))?;
        i64::try_from(handle_ref.port.post(message)).map_err(|_| "the port numbered more inputs than an i64 holds".to_string())
    }));
    match result {
        Ok(Ok(input)) => input,
        Ok(Err(e)) => {
            set_error(handle_ref, e);
            -1
        }
        Err(_) => {
            set_error(handle_ref, "panic during post");
            -1
        }
    }
}

/// Run the turns landed answers left, then what was posted, on the calling thread, at the host's monotonic `now_ms`,
/// until every job waits on an answer. A run that finds another thread running the port leaves this run's inputs to it.
///
/// # Safety
/// `handle` must be valid or null.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_run(handle: *mut OrbitalKernelHandle, now_ms: u64) {
    if handle.is_null() {
        return;
    }
    let handle_ref = &*handle;
    let ran = catch_unwind(AssertUnwindSafe(|| {
        handle_ref.port.run(now_ms);
    }));
    if ran.is_err() {
        set_error(handle_ref, "panic during run");
    }
}

/// Everything the port asks of the host now, in order: a JSON array of `ClientOut` (`[]` when nothing is owed). Free
/// it with `orbital_kernel_free_string`.
///
/// # Safety
/// `handle` must be valid.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_take(handle: *mut OrbitalKernelHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    match catch_unwind(AssertUnwindSafe(|| hand_over(&handle_ref.taken, || handle_ref.port.take()))) {
        Ok(Ok(text)) => to_c_string(text),
        Ok(Err(e)) => json_error(handle_ref, e),
        Err(_) => json_error(handle_ref, "panic during take"),
    }
}

/// The dispatch a host's answer to a host ask starts, by the one rule every client host returns its asks through
/// (`client_core::host_ask_route_json`): `{ trait, entityId?, event, payload }` JSON, `null` when the ask declared no
/// route for the outcome. `completion_json` is the ask's declared completion, `outcome_json` `{ ok }`, `{ error, kind }`
/// or `{ unprovided }`. Free it with `orbital_kernel_free_string`.
///
/// # Safety
/// `handle` must be valid; both strings valid C strings.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_host_ask_route(
    handle: *mut OrbitalKernelHandle,
    completion_json: *const c_char,
    outcome_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let completion = read_str(completion_json).ok_or("completion_json is null/invalid utf-8")?;
        let outcome = read_str(outcome_json).ok_or("outcome_json is null/invalid utf-8")?;
        orbital_core::client::client_core::host_ask_route_json(completion, outcome)
    }));
    match result {
        Ok(Ok(route)) => to_json(handle_ref, &route),
        Ok(Err(e)) => json_error(handle_ref, e),
        Err(_) => json_error(handle_ref, "panic during host_ask_route"),
    }
}

/// The frame delta a painter at version `since` of this kernel's frames needs (`FrameDelta` JSON): empty when it is
/// current, else a snapshot of every frame (EXEC-DIST-7). Free it with `orbital_kernel_free_string`.
///
/// # Safety
/// `handle` must be valid.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_frames_since(
    handle: *mut OrbitalKernelHandle,
    since: u64,
) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| handle_ref.embedded().frames_since(since)));
    match result {
        Ok(Ok(delta)) => to_json(handle_ref, &delta),
        Ok(Err(e)) => json_error(handle_ref, e),
        Err(_) => json_error(handle_ref, "panic during frames_since"),
    }
}

/// Current state name for a trait instance, or `""` for a trait the program does not declare. Plain string,
/// not JSON. Null, with `last_error` set, when the call failed.
///
/// # Safety
/// `handle` must be valid; `trait_name` must be a valid C string; `entity_id`
/// may be null.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_get_state(
    handle: *mut OrbitalKernelHandle,
    trait_name: *const c_char,
    entity_id: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<String, String> {
        let trait_name = read_str(trait_name).ok_or("trait_name is null/invalid utf-8")?;
        let entity_id = if entity_id.is_null() { None } else { Some(read_str(entity_id).ok_or("entity_id is invalid utf-8")?) };
        Ok(handle_ref.embedded().get_state(trait_name, entity_id))
    }));

    match result {
        Ok(Ok(state)) => to_c_string(state),
        Ok(Err(e)) => {
            set_error(handle_ref, e);
            ptr::null_mut()
        }
        Err(_) => {
            set_error(handle_ref, "panic during get_state");
            ptr::null_mut()
        }
    }
}

/// Every trait state across ALL orbitals (a trait name declared by more than
/// one orbital is listed under `ambiguousTraits` as `{trait, orbitals}`, never
/// in `states`) plus the resolved
/// `@currentTheme`: `{"states": {"<trait>": "<state>", ...}, "theme":
/// ResolvedTheme {key, base, mode, tokens}, "canvasTheme", "motion"}` (`entity_id = "singleton"` per
/// trait).
///
/// # Safety
/// `handle` must be valid.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_snapshot(handle: *mut OrbitalKernelHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    match catch_unwind(AssertUnwindSafe(|| handle_ref.embedded().snapshot())) {
        Ok(snapshot) => to_json(handle_ref, &snapshot),
        Err(_) => json_error(handle_ref, "panic during snapshot"),
    }
}

/// The entries the schedule this kernel follows recorded (`RuntimeKernel::recorded_schedule`), as a JSON array in the
/// shape host twins spell them; `[]` while the kernel follows none.
///
/// # Safety
/// `handle` must be valid.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_schedule(handle: *mut OrbitalKernelHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    match catch_unwind(AssertUnwindSafe(|| handle_ref.embedded().kernel().recorded_schedule())) {
        Ok(recorded) => to_json(handle_ref, &recorded),
        Err(_) => json_error(handle_ref, "panic during schedule"),
    }
}

/// Resolve a row-set reference (`ref_json` = a `RowSetRef`, the `ref` of a `$rowSet` marker) by where its rows are
/// held (`ClientKernel::resolve_rows_through`): a client-resident entity's rows as they are now, re-checked against the
/// `@read` policy of the identity bound to the handle's session (anonymous when none is), with the re-counted total, as `{"rows": [...], "total": N}`. A reference
/// the client cannot resolve, a server-held entity's among them, answers `{"error": ...}` and sets `last_error`.
///
/// # Safety
/// `handle` must be valid; `ref_json` must be a valid C string.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_resolve_rows(
    handle: *mut OrbitalKernelHandle,
    ref_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let ref_json = read_str(ref_json).ok_or("ref_json is null/invalid utf-8")?;
        let reference: orbital_core::runtime::row_query::RowSetRef =
            orbital_core::json_value::from_json_str(ref_json).map_err(|e| format!("parse ref_json: {e}"))?;
        handle_ref.port.kernel().resolve_rows_through(&reference, None)
    }));
    match result {
        Ok(Ok(page)) => to_json(handle_ref, &page),
        Ok(Err(e)) => json_error(handle_ref, e),
        Err(_) => json_error(handle_ref, "panic during resolve_rows"),
    }
}

/// Set the kernel's tracked light/dark toggle (`"light"|"dark"`), overriding
/// the mode encoded in a declared theme's key suffix on every subsequent
/// `@currentTheme` resolution (`RuntimeKernel::set_theme_mode`). No return
/// value; an invalid `mode` string sets `last_error` and is a no-op.
///
/// # Safety
/// `handle` must be valid; `mode` must be a valid C string.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_set_theme_mode(
    handle: *mut OrbitalKernelHandle,
    mode: *const c_char,
) {
    if handle.is_null() {
        return;
    }
    let handle_ref = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| {
        parse_theme_mode(read_str(mode).ok_or("mode is null/invalid utf-8")?)
    }));

    match result {
        Ok(Ok(mode)) => handle_ref.embedded().set_theme_mode(mode),
        Ok(Err(e)) => set_error(handle_ref, e),
        Err(_) => set_error(handle_ref, "panic during set_theme_mode"),
    }
}

/// The handle's last recorded error message (`""` if none since the last
/// call that succeeded and cleared nothing — errors accumulate until the
/// next failing call overwrites them; callers read this right after a
/// null/`{"error":...}` return).
///
/// # Safety
/// `handle` must be valid.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_last_error(
    handle: *mut OrbitalKernelHandle,
) -> *mut c_char {
    if handle.is_null() {
        return to_c_string(String::new());
    }
    let handle_ref = &*handle;
    to_c_string(handle_ref.last_error.lock().clone())
}

/// Free a string returned by any `orbital_kernel_*` function.
///
/// # Safety
/// `s` must have been returned by an `orbital_kernel_*` function (or null),
/// and must not be used after this call.
#[no_mangle]
pub unsafe extern "C" fn orbital_kernel_free_string(s: *mut c_char) {
    if !s.is_null() {
        let _ = CString::from_raw(s);
        OUTSTANDING_STRINGS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Process-wide count of strings an `orbital_kernel_*` function returned that
/// `orbital_kernel_free_string` has not freed yet. A host that frees every
/// result reads `0` once its calls are done; the device benchmark gates on it.
#[no_mangle]
pub extern "C" fn orbital_kernel_outstanding_strings() -> i64 {
    OUTSTANDING_STRINGS.load(Ordering::Relaxed)
}

/// Debug C ABI outside `KERNEL_C_SYMBOLS`: read by the device benchmark, never part of a generated bridge.
pub const DEBUG_C_SYMBOLS: &[&str] = &["orbital_kernel_outstanding_strings"];

/// The `orbital_kernel_*` C ABI this module defines, kept next to the
/// definitions (mirrors `jni_bridge::JNI_SYMBOLS`) so the iOS/Android bridge
/// generation tests can assert coverage without a hand-typed twin.
pub const KERNEL_C_SYMBOLS: &[&str] = &[
    "orbital_kernel_init",
    "orbital_kernel_destroy",
    "orbital_kernel_post",
    "orbital_kernel_run",
    "orbital_kernel_on_landed",
    "orbital_kernel_take",
    "orbital_kernel_host_ask_route",
    "orbital_kernel_get_state",
    "orbital_kernel_snapshot",
    "orbital_kernel_resolve_rows",
    "orbital_kernel_set_theme_mode",
    "orbital_kernel_last_error",
    "orbital_kernel_free_string",
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ffi::CString;

    /// Guards against `KERNEL_C_SYMBOLS` drifting from the `fn` definitions.
    #[test]
    fn kernel_c_symbols_match_declared_fns() {
        let src = include_str!("kernel_c_api.rs");
        for sym in KERNEL_C_SYMBOLS {
            let needle = format!("fn {sym}(");
            assert!(
                src.contains(&needle),
                "KERNEL_C_SYMBOLS lists {sym:?} but no `fn {sym}(` found"
            );
        }
    }

    // Must resolve with no `uses` peers: a crate's tests never depend on
    // sibling packages (`std-notes.orb` needs the `almadar-behaviors`
    // monorepo sibling and isn't available to a standalone checkout).
    fn resolved_schema_json() -> String {
        crate::resolved_fixture("basic-entity")
    }

    pub(crate) const FIRST_ORBITAL: &str = "Task Management";
    pub(crate) const SECOND_ORBITAL: &str = "Chore Management";

    /// `01-basic-entity.orb` plus a clone of its orbital under
    /// `SECOND_ORBITAL` (entity `Chore`, trait named `second_trait`). Passing
    /// the first orbital's own trait name (`TaskCRUD`) makes it ambiguous.
    pub(crate) fn two_orbital_schema_json(second_trait: &str) -> String {
        match second_trait {
            "ChoreCRUD" => crate::resolved_fixture("two-orbital-chore"),
            "TaskCRUD" => crate::resolved_fixture("two-orbital-task"),
            other => panic!("no resolved two-orbital fixture for trait {other}"),
        }
    }

    unsafe fn init_two_orbital_handle(second_trait: &str) -> *mut OrbitalKernelHandle {
        let schema_json = cstr(&two_orbital_schema_json(second_trait));
        let client_id = cstr("test-client");
        orbital_kernel_init(schema_json.as_ptr(), client_id.as_ptr(), c"whole".as_ptr())
    }

    #[test]
    fn snapshot_lists_traits_of_every_orbital_and_reports_ambiguous_ones() {
        unsafe {
            let handle = init_two_orbital_handle("ChoreCRUD");
            let snap = orbital_kernel_snapshot(handle);
            let v: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(snap).to_str().unwrap()).unwrap();
            orbital_kernel_free_string(snap);
            assert!(v["states"].get("TaskCRUD").is_some(), "{v}");
            assert!(v["states"].get("ChoreCRUD").is_some(), "{v}");
            assert_eq!(v["ambiguousTraits"], serde_json::json!([]));
            orbital_kernel_destroy(handle);

            let handle = init_two_orbital_handle("TaskCRUD");
            let snap = orbital_kernel_snapshot(handle);
            let v: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(snap).to_str().unwrap()).unwrap();
            orbital_kernel_free_string(snap);
            assert!(
                v["states"].get("TaskCRUD").is_none(),
                "never overwritten: {v}"
            );
            assert_eq!(v["ambiguousTraits"][0]["trait"], "TaskCRUD");
            assert_eq!(
                v["ambiguousTraits"][0]["orbitals"],
                serde_json::json!([SECOND_ORBITAL, FIRST_ORBITAL])
            );
            orbital_kernel_destroy(handle);
        }
    }

    fn cstr(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    unsafe fn host_ask_route(handle: *mut OrbitalKernelHandle, completion: serde_json::Value, outcome: serde_json::Value) -> serde_json::Value {
        let (completion, outcome) = (cstr(&completion.to_string()), cstr(&outcome.to_string()));
        let raw = orbital_kernel_host_ask_route(handle, completion.as_ptr(), outcome.as_ptr());
        let value = serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
        orbital_kernel_free_string(raw);
        value
    }

    /// P-058 step 11 port stage: a phone returns a host ask through the kernel's one rule (the web host's
    /// `hostAskRoute`), so the route it fires and the payload it carries are never the template's own copy.
    #[test]
    fn a_host_ask_answer_is_the_dispatch_the_kernel_names() {
        unsafe {
            let handle = init_handle();
            let completion = serde_json::json!({ "trait": "Auth", "entityId": "row-1", "key": "in", "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" });
            let ok = host_ask_route(handle, completion.clone(), serde_json::json!({ "ok": { "uid": "u1" } }));
            assert_eq!(ok, serde_json::json!({ "trait": "Auth", "entityId": "row-1", "event": "SIGNED_IN", "payload": { "uid": "u1", "key": "in" } }));
            let refused = host_ask_route(handle, completion, serde_json::json!({ "error": "denied by the provider", "kind": "denied" }));
            assert_eq!(refused["event"], "SIGN_IN_FAILED");
            assert_eq!(refused["payload"], serde_json::json!({ "error": "denied by the provider", "kind": "denied", "key": "in" }));
            orbital_kernel_destroy(handle);
        }
    }

    /// Control: an outcome the ask declared no route for fires nothing; an unreadable outcome is the error, never a route.
    #[test]
    fn control_a_host_ask_outcome_with_no_declared_route_names_no_dispatch() {
        unsafe {
            let handle = init_handle();
            let completion = serde_json::json!({ "trait": "Auth", "success": "SIGNED_IN" });
            assert_eq!(host_ask_route(handle, completion.clone(), serde_json::json!({ "error": "no", "kind": "denied" })), serde_json::Value::Null);
            let unreadable = host_ask_route(handle, completion, serde_json::json!({ "maybe": true }));
            assert!(unreadable["error"].as_str().is_some_and(|e| e.contains("outcome_json")), "{unreadable}");
            orbital_kernel_destroy(handle);
        }
    }

    unsafe fn init_handle() -> *mut OrbitalKernelHandle {
        let schema_json = cstr(&resolved_schema_json());
        let client_id = cstr("test-client");
        orbital_kernel_init(schema_json.as_ptr(), client_id.as_ptr(), c"whole".as_ptr())
    }

    unsafe fn post(handle: *mut OrbitalKernelHandle, message: serde_json::Value) -> i64 {
        orbital_kernel_post(handle, cstr(&message.to_string()).as_ptr())
    }

    unsafe fn take(handle: *mut OrbitalKernelHandle) -> Vec<serde_json::Value> {
        let out = orbital_kernel_take(handle);
        assert!(!out.is_null());
        let outs = serde_json::from_str(CStr::from_ptr(out).to_str().unwrap()).unwrap();
        orbital_kernel_free_string(out);
        outs
    }

    /// P-058 W12: a phone drives the kernel through `post`, `run` and `take` alone: it answers the register, then each
    /// `post` out with the raw answer, and the input it posted ends `done`.
    #[test]
    fn a_host_drives_a_dispatch_through_post_run_and_take() {
        unsafe {
            let handle = init_handle();
            let input = post(handle, serde_json::json!({ "kind": "dispatch", "trait": "TaskCRUD", "event": "INIT", "payload": {} }));
            assert_eq!(input, 0);
            let mut kinds = Vec::new();
            for _ in 0..8 {
                orbital_kernel_run(handle, 0);
                let outs = take(handle);
                if outs.is_empty() {
                    break;
                }
                for out in outs {
                    let kind = out["kind"].as_str().unwrap().to_string();
                    match kind.as_str() {
                        "register" => {
                            post(handle, serde_json::json!({ "kind": "registered", "answer": { "kind": "answered", "status": 404, "body": "" } }));
                        }
                        "post" => {
                            assert_eq!(out["leg"]["event"], "INIT", "{out}");
                            let body = serde_json::json!({ "success": true }).to_string();
                            post(handle, serde_json::json!({ "kind": "answer", "ask": out["ask"], "answer": { "kind": "answered", "status": 200, "body": body } }));
                        }
                        "done" => assert_eq!(out["input"], input, "{out}"),
                        _ => {}
                    }
                    kinds.push(kind);
                }
            }
            for kind in ["register", "local", "post", "done"] {
                assert!(kinds.iter().any(|k| k == kind), "{kind} in {kinds:?}");
            }
            assert!(!kinds.iter().any(|k| k == "failed"), "{kinds:?}");
            orbital_kernel_destroy(handle);
        }
    }

    /// EXEC-IDENTITY-4: a phone reports a finished host ask with the port's own `hostAsked` message, and the port answers it done.
    #[test]
    fn a_host_reports_a_finished_host_ask_through_post() {
        unsafe {
            let handle = init_handle();
            let input = post(handle, serde_json::json!({ "kind": "hostAsked", "op": "auth/sign-out", "succeeded": true }));
            assert!(input >= 0, "the port reads a hostAsked message");
            orbital_kernel_run(handle, 0);
            let outs = take(handle);
            assert!(outs.iter().any(|out| out["kind"] == "done" && out["input"] == input), "{outs:?}");
            orbital_kernel_destroy(handle);
        }
    }

    extern "C" fn count_wake(context: *mut std::ffi::c_void) {
        unsafe { &*(context as *const std::sync::atomic::AtomicUsize) }.fetch_add(1, Ordering::SeqCst);
    }

    /// The registered wake reaches the host with its context when the kernel calls it, here because a run left with an
    /// earlier wake than it entered with (a mounted page's ticks), and never after the handle is destroyed.
    #[test]
    fn a_registered_wake_is_told_with_its_context_and_never_after_destroy() {
        unsafe {
            let wakes = std::sync::atomic::AtomicUsize::new(0);
            let schema_json = cstr(&crate::resolved_fixture("tick-counter"));
            let client_id = cstr("test-client");
            let handle = orbital_kernel_init(schema_json.as_ptr(), client_id.as_ptr(), c"whole".as_ptr());
            orbital_kernel_on_landed(handle, count_wake, std::ptr::from_ref(&wakes).cast_mut().cast());
            post(handle, serde_json::json!({ "kind": "registered", "answer": { "kind": "answered", "status": 404, "body": "" } }));
            orbital_kernel_run(handle, 0);
            take(handle);
            assert_eq!(wakes.load(Ordering::SeqCst), 0, "registering wakes nobody");
            post(handle, serde_json::json!({ "kind": "enter", "mountKey": "page", "traits": ["Ticker", "Listener"] }));
            orbital_kernel_run(handle, 0);
            assert_eq!(wakes.load(Ordering::SeqCst), 1, "{:?}", take(handle));
            let hook = (&*handle).landed.clone();
            orbital_kernel_destroy(handle);
            hook.tell();
            assert_eq!(wakes.load(Ordering::SeqCst), 1, "a destroyed handle wakes nobody");
        }
    }

    /// Control: work the host's own run does, with no answer landing off its thread, wakes nobody.
    #[test]
    fn control_a_run_where_nothing_lands_wakes_nobody() {
        unsafe {
            let wakes = std::sync::atomic::AtomicUsize::new(0);
            let handle = init_handle();
            orbital_kernel_on_landed(handle, count_wake, std::ptr::from_ref(&wakes).cast_mut().cast());
            let input = post(handle, serde_json::json!({ "kind": "hostAsked", "op": "auth/sign-out", "succeeded": true }));
            orbital_kernel_run(handle, 0);
            assert!(take(handle).iter().any(|out| out["kind"] == "done" && out["input"] == input));
            assert_eq!(wakes.load(Ordering::SeqCst), 0);
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn control_a_message_the_port_cannot_read_is_refused_with_its_reason() {
        unsafe {
            let handle = init_handle();
            assert_eq!(post(handle, serde_json::json!({ "kind": "nonsense" })), -1);
            let error = orbital_kernel_last_error(handle);
            let message = CStr::from_ptr(error).to_str().unwrap().to_string();
            orbital_kernel_free_string(error);
            assert!(message.starts_with("parse message_json"), "{message}");
            assert!(take(handle).is_empty(), "control: a refused message causes nothing");
            assert_eq!(orbital_kernel_post(ptr::null_mut(), ptr::null()), -1, "edge: a null handle");
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn a_digest_that_is_no_hash_is_refused_and_not_answered_as_not_held() {
        unsafe {
            assert_eq!(orbital_program_held(c"zz".as_ptr()), -1);
            let reason = orbital_kernel_init_error();
            assert!(CStr::from_ptr(reason).to_str().unwrap().starts_with("program-digest"));
            orbital_kernel_free_string(reason);
            assert_eq!(orbital_program_held(ptr::null()), -1);
            let unheld = cstr(&"0".repeat(64));
            assert_eq!(orbital_program_held(unheld.as_ptr()), 0, "control: a hash nothing holds");
        }
    }

    #[test]
    fn another_threads_open_never_replaces_this_threads_reason() {
        unsafe {
            set_init_error("mine");
            std::thread::spawn(|| set_init_error("theirs")).join().unwrap();
            let reason = orbital_kernel_init_error();
            assert_eq!(CStr::from_ptr(reason).to_str().unwrap(), "mine");
            orbital_kernel_free_string(reason);
            set_init_error("");
            let cleared = orbital_kernel_init_error();
            assert_eq!(CStr::from_ptr(cleared).to_str().unwrap(), "", "control: this thread clears its own");
            orbital_kernel_free_string(cleared);
        }
    }

    struct Out(bool);

    impl Serialize for Out {
        fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
            if self.0 {
                to.serialize_bool(true)
            } else {
                Err(serde::ser::Error::custom("unwritable"))
            }
        }
    }

    #[test]
    fn outputs_that_do_not_encode_are_kept() {
        let held = Mutex::new(Vec::new());
        let mut queued = vec![Out(true), Out(false)].into_iter();
        assert!(hand_over(&held, || queued.next()).is_err());
        assert_eq!(held.lock().len(), 2);
    }

    #[test]
    fn control_outputs_that_encode_are_handed_over_once() {
        let held = Mutex::new(Vec::new());
        let mut queued = vec![Out(true)].into_iter();
        assert_eq!(hand_over(&held, || queued.next()).unwrap(), "[true]");
        assert_eq!(hand_over(&held, || queued.next()).unwrap(), "[]");
    }

    #[test]
    fn init_destroy_round_trip() {
        unsafe {
            let handle = init_handle();
            assert!(!handle.is_null());
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn init_null_args_returns_null() {
        unsafe {
            assert!(orbital_kernel_init(ptr::null(), ptr::null(), ptr::null()).is_null());
        }
    }

    #[test]
    fn seed_get_state_snapshot_round_trip() {
        unsafe {
            let handle = init_handle();
            assert!(!handle.is_null());

            let rows: Vec<orbital_core::Value> = serde_json::from_str(r#"[{"id":"n1","title":"hello"}]"#).unwrap();
            let handle_ref = &*handle;
            handle_ref.embedded().seed("Task", rows).unwrap();

            let snap = orbital_kernel_snapshot(handle);
            assert!(!snap.is_null());
            let snap_s = CStr::from_ptr(snap).to_str().unwrap().to_string();
            assert!(snap_s.contains("\"states\""));
            orbital_kernel_free_string(snap);

            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn snapshot_carries_the_canvas_theme_of_the_resolved_theme_and_follows_the_mode() {
        unsafe {
            let handle = init_handle();
            let read = |h| {
                let snap = orbital_kernel_snapshot(h);
                let v: serde_json::Value =
                    serde_json::from_str(CStr::from_ptr(snap).to_str().unwrap()).unwrap();
                orbital_kernel_free_string(snap);
                v
            };
            let light = read(handle);
            let tokens: orbital_core::schema::ThemeTokens =
                serde_json::from_value(light["theme"]["tokens"].clone()).unwrap();
            let expected = orbital_core::runtime::canvas_theme::canvas_theme(&tokens);
            assert_eq!(
                light["canvasTheme"],
                serde_json::to_value(&expected).unwrap()
            );

            let dark = cstr("dark");
            orbital_kernel_set_theme_mode(handle, dark.as_ptr());
            let dark_snap = read(handle);
            assert_ne!(
                dark_snap["canvasTheme"]["ground"],
                light["canvasTheme"]["ground"]
            );
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn snapshot_carries_the_resolved_motion_of_the_theme() {
        unsafe {
            let handle = init_handle();
            let snap = orbital_kernel_snapshot(handle);
            let v: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(snap).to_str().unwrap()).unwrap();
            orbital_kernel_free_string(snap);
            let tokens: orbital_core::schema::ThemeTokens =
                serde_json::from_value(v["theme"]["tokens"].clone()).unwrap();
            let expected = orbital_core::runtime::motion::resolve_motion(&tokens);
            assert_eq!(v["motion"], serde_json::to_value(&expected).unwrap());
            assert!(v["motion"]["shapes"]["modalEnter"]["scale"].is_number());
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn snapshot_includes_resolved_theme() {
        unsafe {
            let handle = init_handle();
            assert!(!handle.is_null());
            let snap = orbital_kernel_snapshot(handle);
            assert!(!snap.is_null());
            let snap_s = CStr::from_ptr(snap).to_str().unwrap().to_string();
            assert!(
                snap_s.contains("\"theme\""),
                "expected theme in snapshot, got {snap_s}"
            );
            assert!(
                snap_s.contains("\"mode\":\"light\""),
                "expected default light mode, got {snap_s}"
            );
            orbital_kernel_free_string(snap);
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn set_theme_mode_flips_snapshot_mode() {
        unsafe {
            let handle = init_handle();
            assert!(!handle.is_null());
            let dark = cstr("dark");
            orbital_kernel_set_theme_mode(handle, dark.as_ptr());
            let snap = orbital_kernel_snapshot(handle);
            let snap_s = CStr::from_ptr(snap).to_str().unwrap().to_string();
            assert!(
                snap_s.contains("\"mode\":\"dark\""),
                "expected dark mode after toggle, got {snap_s}"
            );
            orbital_kernel_free_string(snap);
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn set_theme_mode_invalid_sets_last_error() {
        unsafe {
            let handle = init_handle();
            assert!(!handle.is_null());
            let bogus = cstr("sepia");
            orbital_kernel_set_theme_mode(handle, bogus.as_ptr());
            let err = orbital_kernel_last_error(handle);
            let err_s = CStr::from_ptr(err).to_str().unwrap().to_string();
            assert!(err_s.contains("unknown theme mode"), "got {err_s}");
            orbital_kernel_free_string(err);
            orbital_kernel_destroy(handle);
        }
    }

    unsafe fn last_error(handle: *mut OrbitalKernelHandle) -> String {
        let raw = orbital_kernel_last_error(handle);
        let message = CStr::from_ptr(raw).to_str().unwrap().to_string();
        orbital_kernel_free_string(raw);
        message
    }

    #[test]
    fn a_state_read_with_an_unreadable_argument_is_null_with_the_reason() {
        unsafe {
            let handle = init_handle();
            assert!(orbital_kernel_get_state(handle, ptr::null(), ptr::null()).is_null());
            assert!(last_error(handle).starts_with("trait_name"));
            let (name, bad_id) = (cstr("TaskCRUD"), CString::new(vec![0xff_u8]).unwrap());
            assert!(orbital_kernel_get_state(handle, name.as_ptr(), bad_id.as_ptr()).is_null(), "never read as no entity id");
            assert!(last_error(handle).starts_with("entity_id"));
            orbital_kernel_destroy(handle);
        }
    }

    #[test]
    fn control_a_state_read_answers_the_kernels_state_and_empty_for_an_undeclared_trait() {
        unsafe {
            let handle = init_handle();
            let read = |name: &str| {
                let raw = orbital_kernel_get_state(handle, cstr(name).as_ptr(), ptr::null());
                assert!(!raw.is_null());
                let state = CStr::from_ptr(raw).to_str().unwrap().to_string();
                orbital_kernel_free_string(raw);
                state
            };
            assert!(!read("TaskCRUD").is_empty());
            assert_eq!(read("NoSuchTrait"), "");
            assert_eq!(last_error(handle), "");
            orbital_kernel_destroy(handle);
        }
    }
}
