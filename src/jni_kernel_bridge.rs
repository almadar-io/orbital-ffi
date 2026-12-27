//! JNI bridge: real marshaling from the `Java_generated_patterns_core_OrbitalKernelBridge_*`
//! name-mangled symbols the Kotlin `external fun` declarations in
//! `OrbitalKernelBridge.kt` expect, onto [`crate::kernel_c_api`]'s
//! `orbital_kernel_*` C ABI — the JNI twin of `jni_bridge.rs` (which does the
//! same for the renderer C ABI). No kernel logic lives here: every fn below
//! marshals its `JString` args into `CString`s via [`crate::jni_util`], calls
//! straight through to `kernel_c_api`, and marshals the C string/pointer
//! result back into a `jstring`/`jlong`.
//!
//! A `jstring` is an opaque JNI object reference, never a `*const c_char` —
//! `CStr::from_ptr` on one is undefined behavior. Every fn's body also runs
//! under [`crate::jni_util::catch_panic`]: a panic must never unwind across
//! the JNI boundary into the JVM.

use crate::jni_util::{catch_panic, required_cstring, string_to_jstring, take_c_string_as_jstring};
use crate::kernel_c_api::{
    record_bridge_panic, set_init_error, orbital_kernel_destroy, orbital_kernel_frames_since, orbital_kernel_free_string,
    orbital_kernel_get_state, orbital_kernel_init, orbital_kernel_init_error,
    orbital_kernel_last_error, orbital_kernel_outstanding_strings, orbital_kernel_post,
    orbital_kernel_resolve_rows, orbital_kernel_run, orbital_kernel_set_theme_mode,
    orbital_kernel_host_ask_route, orbital_kernel_snapshot, orbital_kernel_take, orbital_language_install, OrbitalKernelHandle,
};
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jlong, jstring};
use jni::JNIEnv;
use std::ffi::{CStr, CString};

/// The exported `Java_generated_patterns_core_OrbitalKernelBridge_*` symbols this module
/// defines, kept next to the definitions so the list cannot drift out of
/// sync (see `kernel_jni_symbols_match_declared_fns` below) and so the
/// iOS/Android bridge-emission tests can read it instead of hand-typing a
/// twin.
///
/// No `nativeFreeString`: every result here is copied into a `jstring` (a
/// JVM-owned, GC-managed object) and the C string freed internally via
/// `orbital_kernel_free_string` before returning — there is no raw C pointer
/// left for Kotlin to free.
pub const KERNEL_JNI_SYMBOLS: &[&str] = &[
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeInit",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeInitFromFile",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeInitError",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeInstallLanguage",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeDestroy",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativePost",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeRun",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeOnLanded",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeTake",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeHostAskRoute",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeFramesSince",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeGetState",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSnapshot",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeResolveRows",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSetThemeMode",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeLastError",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeOutstandingStrings",
];

fn handle_of(handle: jlong) -> *mut OrbitalKernelHandle {
    handle as *mut OrbitalKernelHandle
}

/// `door`'s answer, or `sentinel` when an argument was unreadable or a panic was caught, with that reason on `handle`'s `last_error`.
fn settle<T>(handle: jlong, door: &str, outcome: Result<Option<T>, String>, sentinel: T) -> T {
    let reason = match outcome {
        Ok(Some(answer)) => return answer,
        Ok(None) => format!("{door}: an argument is null, unreadable or holds a NUL"),
        Err(message) => message,
    };
    unsafe { record_bridge_panic(handle_of(handle), &reason) };
    sentinel
}

/// A time or frame id as the host states it: the kernel's are unsigned, so a negative one is refused.
fn unsigned(door: &str, name: &str, value: jlong) -> Result<u64, String> {
    u64::try_from(value).map_err(|_| format!("{door}: {name} is negative ({value})"))
}

/// The resolved program in the file at `path`, as `orbital_kernel_init` takes it.
fn program_file(path: &CStr) -> Result<CString, String> {
    let path = path.to_str().map_err(|e| format!("the program path is not utf-8: {e}"))?;
    let program = std::fs::read(path).map_err(|e| format!("read program {path}: {e}"))?;
    CString::new(program).map_err(|e| format!("program {path} holds a NUL: {e}"))
}

/// The handle an init answered, or `0` with the reason it never reached the kernel in `nativeInitError`.
fn init_answer(outcome: Result<Result<jlong, String>, String>) -> jlong {
    outcome.and_then(|opened| opened).unwrap_or_else(|reason| {
        set_init_error(&reason);
        0
    })
}

/// JNI entry: `OrbitalKernelBridge.nativeInitFromFile(path, clientId, halves)`: [`nativeInit`] with the resolved schema read
/// from `path` on the native side, so a large program never becomes a JVM string. `0` on an unreadable file too.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInitFromFile<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
    client_id: JString<'local>,
    halves: JString<'local>,
) -> jlong {
    init_answer(catch_panic(|| -> Result<jlong, String> {
        let path = required_cstring(&mut env, &path).ok_or("path is null, unreadable or holds a NUL")?;
        let client = required_cstring(&mut env, &client_id).ok_or("clientId is null, unreadable or holds a NUL")?;
        let halves = required_cstring(&mut env, &halves).ok_or("halves is null, unreadable or holds a NUL")?;
        let schema = program_file(&path)?;
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr(), halves.as_ptr()) };
        Ok(handle as jlong)
    }))
}

/// JNI entry: `OrbitalKernelBridge.nativeInit(resolvedSchemaJson, clientId, halves)`.
/// Returns `0` (Kotlin reads this as `null`) on a null/invalid arg, a schema
/// that fails to parse/register, or a panic — there is no handle yet to
/// report `lastError` through, so the reason is in `nativeInitError`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInit<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    resolved_schema_json: JString<'local>,
    client_id: JString<'local>,
    halves: JString<'local>,
) -> jlong {
    init_answer(catch_panic(|| -> Result<jlong, String> {
        let schema = required_cstring(&mut env, &resolved_schema_json).ok_or("resolvedSchemaJson is null, unreadable or holds a NUL")?;
        let client = required_cstring(&mut env, &client_id).ok_or("clientId is null, unreadable or holds a NUL")?;
        let halves = required_cstring(&mut env, &halves).ok_or("halves is null, unreadable or holds a NUL")?;
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr(), halves.as_ptr()) };
        Ok(handle as jlong)
    }))
}

/// JNI entry: `OrbitalKernelBridge.nativeDestroy(handle)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeDestroy<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = catch_panic(|| unsafe { orbital_kernel_destroy(handle_of(handle)) });
}

/// JNI entry: `OrbitalKernelBridge.nativePost(handle, messageJson)`: the input number, `-1` when the message is refused.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativePost<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    message_json: JString<'local>,
) -> jlong {
    let outcome = catch_panic(|| {
        let message_json = required_cstring(&mut env, &message_json)?;
        Some(unsafe { orbital_kernel_post(handle_of(handle), message_json.as_ptr()) })
    });
    settle(handle, "nativePost", outcome, -1)
}

/// JNI entry: `OrbitalKernelBridge.nativeRun(handle, nowMs)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeRun<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    now_ms: jlong,
) {
    let outcome = unsigned("nativeRun", "nowMs", now_ms).and_then(|now| catch_panic(|| unsafe { orbital_kernel_run(handle_of(handle), now) }));
    settle(handle, "nativeRun", outcome.map(Some), ());
}

/// JNI entry: `OrbitalKernelBridge.nativeOnLanded(handle, callback)`: `callback.onLanded()` is called on a kernel
/// worker thread when an answer lands, and on the host's own thread, inside a native call, when that call moves the
/// next wake earlier; it only posts `nativeRun` to the thread that drives this kernel, never calling it directly, and
/// the host holds no lock `onLanded` takes while it calls a native door. The handle holds `callback` until
/// `nativeDestroy`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeOnLanded<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    callback: JObject<'local>,
) {
    let outcome = catch_panic(|| {
        // SAFETY: a non-zero handle is one `nativeInit` answered and `nativeDestroy` has not taken.
        let handle_ref = unsafe { handle_of(handle).as_ref() }?;
        let held = env.get_java_vm().and_then(|vm| Ok((vm, env.new_global_ref(&callback)?)));
        match held {
            Ok((vm, callback)) => handle_ref.wake_host_with(Box::new(move || {
                let told = vm.attach_current_thread().and_then(|mut env| {
                    let called = env.call_method(&callback, "onLanded", "()V", &[]).map(|_| ());
                    if env.exception_check()? {
                        env.exception_describe()?;
                        env.exception_clear()?;
                    }
                    called
                });
                if let Err(error) = told {
                    tracing::error!(target: "almadar::ffi", %error, "onLanded was not called");
                }
            })),
            Err(error) => unsafe { record_bridge_panic(handle_of(handle), &format!("nativeOnLanded: {error}")) },
        }
        Some(())
    });
    settle(handle, "nativeOnLanded", outcome, ());
}

/// JNI entry: `OrbitalKernelBridge.nativeTake(handle)`: the `ClientOut` JSON array owed now.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeTake<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    let outcome = catch_panic(|| {
        let raw = unsafe { orbital_kernel_take(handle_of(handle)) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    settle(handle, "nativeTake", outcome, std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeHostAskRoute(handle, completionJson, outcomeJson)`: the dispatch a host ask's
/// outcome starts (`{ trait, entityId?, event, payload }` JSON), `null` JSON when its ask declared no route for it.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeHostAskRoute<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    completion_json: JString<'local>,
    outcome_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let completion_json = required_cstring(&mut env, &completion_json)?;
        let outcome_json = required_cstring(&mut env, &outcome_json)?;
        let raw = unsafe { orbital_kernel_host_ask_route(handle_of(handle), completion_json.as_ptr(), outcome_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    settle(handle, "nativeHostAskRoute", outcome, std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeFramesSince(handle, since)`: the `FrameDelta` JSON a painter at `since` needs.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeFramesSince<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    since: jlong,
) -> jstring {
    let outcome = unsigned("nativeFramesSince", "since", since).and_then(|since| {
        catch_panic(|| {
            let raw = unsafe { orbital_kernel_frames_since(handle_of(handle), since) };
            Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
        })
    });
    settle(handle, "nativeFramesSince", outcome, std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeOutstandingStrings()`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeOutstandingStrings<
    'local,
>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jlong {
    orbital_kernel_outstanding_strings()
}

/// JNI entry: `OrbitalKernelBridge.nativeGetState(handle, trait, entityId)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeGetState<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    trait_name: JString<'local>,
    entity_id: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let trait_name = required_cstring(&mut env, &trait_name)?;
        let entity_id = if entity_id.is_null() { None } else { Some(required_cstring(&mut env, &entity_id)?) };
        let raw = unsafe {
            orbital_kernel_get_state(
                handle_of(handle),
                trait_name.as_ptr(),
                entity_id
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    settle(handle, "nativeGetState", outcome, std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeSnapshot(handle)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeSnapshot<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    let outcome = catch_panic(|| {
        let raw = unsafe { orbital_kernel_snapshot(handle_of(handle)) };
        unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) }
    });
    settle(handle, "nativeSnapshot", outcome.map(Some), std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeResolveRows(handle, refJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeResolveRows<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    ref_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let ref_json = required_cstring(&mut env, &ref_json)?;
        let raw = unsafe { orbital_kernel_resolve_rows(handle_of(handle), ref_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    settle(handle, "nativeResolveRows", outcome, std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeSetThemeMode(handle, mode)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeSetThemeMode<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    mode: JString<'local>,
) {
    let outcome = catch_panic(|| {
        let mode = required_cstring(&mut env, &mode)?;
        unsafe { orbital_kernel_set_theme_mode(handle_of(handle), mode.as_ptr()) };
        Some(())
    });
    settle(handle, "nativeSetThemeMode", outcome, ());
}

/// JNI entry: `OrbitalKernelBridge.nativeLastError(handle)`. Always returns a
/// non-null `jstring` (`""` when nothing has failed) — `orbital_kernel_last_error`
/// never returns a null C string, matching Kotlin's non-optional `String`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeLastError<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    let outcome = catch_panic(|| {
        let raw = unsafe { orbital_kernel_last_error(handle_of(handle)) };
        unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) }
    });
    outcome.unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeInitError()`: why the last init returned `0` (`""` after a success).
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInitError<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let outcome = catch_panic(|| unsafe {
        take_c_string_as_jstring(
            &mut env,
            orbital_kernel_init_error(),
            orbital_kernel_free_string,
        )
    });
    outcome.unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeInstallLanguage(bundle)`: `null` when the bundled `language.json` installed,
/// else why it did not.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInstallLanguage<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    bundle: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let Some(bundle) = required_cstring(&mut env, &bundle) else {
            return string_to_jstring(&mut env, "language bundle is null");
        };
        unsafe {
            take_c_string_as_jstring(
                &mut env,
                orbital_language_install(bundle.as_ptr()),
                orbital_kernel_free_string,
            )
        }
    });
    outcome.unwrap_or(std::ptr::null_mut())
}

#[cfg(test)]
mod tests {
    use super::{orbital_kernel_destroy, orbital_kernel_free_string, orbital_kernel_init, orbital_kernel_last_error, program_file, settle, unsigned, KERNEL_JNI_SYMBOLS};
    use std::ffi::{CStr, CString};

    fn last_error_after(outcome: Result<Option<i64>, String>) -> (i64, String) {
        let schema = CString::new(crate::resolved_fixture("basic-entity")).unwrap();
        let client = CString::new("c").unwrap();
        unsafe {
            let handle = orbital_kernel_init(schema.as_ptr(), client.as_ptr(), c"whole".as_ptr());
            assert!(!handle.is_null());
            let answer = settle(handle as i64, "nativePost", outcome, -1);
            let raw = orbital_kernel_last_error(handle);
            let message = CStr::from_ptr(raw).to_str().unwrap().to_string();
            orbital_kernel_free_string(raw);
            orbital_kernel_destroy(handle);
            (answer, message)
        }
    }

    #[test]
    fn a_call_dropped_for_an_unreadable_argument_leaves_its_reason() {
        let (answer, message) = last_error_after(Ok(None));
        assert_eq!(answer, -1);
        assert!(message.starts_with("nativePost: an argument"), "{message}");
    }

    #[test]
    fn control_a_call_that_answered_leaves_no_reason() {
        assert_eq!(last_error_after(Ok(Some(3))), (3, String::new()));
    }

    #[test]
    fn a_negative_time_or_frame_id_is_refused_with_its_door_and_name() {
        let (answer, message) = last_error_after(unsigned("nativeRun", "nowMs", -1).map(|_| Some(3)));
        assert_eq!(answer, -1);
        assert_eq!(message, "nativeRun: nowMs is negative (-1)");
    }

    #[test]
    fn control_zero_is_a_time_and_a_frame_id() {
        assert_eq!(unsigned("nativeFramesSince", "since", 0), Ok(0));
    }

    #[test]
    fn a_program_file_that_cannot_be_read_names_its_path_and_cause() {
        let missing = CString::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/resolved/no-such.json")).unwrap();
        let reason = program_file(&missing).unwrap_err();
        assert!(reason.starts_with("read program ") && reason.contains("no-such.json"), "{reason}");
    }

    #[test]
    fn control_a_readable_program_file_is_the_program() {
        let path = CString::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/resolved/basic-entity.json")).unwrap();
        assert_eq!(program_file(&path).unwrap().to_str().unwrap(), crate::resolved_fixture("basic-entity"));
    }

    /// The port's `shown` message is the one on-screen door (`frame_tests` drives it): the kernel derives which ticking
    /// traits are on screen, so no bridge names one.
    #[test]
    fn no_exported_symbol_lets_the_host_name_a_ticking_trait() {
        let mut symbols = KERNEL_JNI_SYMBOLS.iter().chain(crate::kernel_c_api::KERNEL_C_SYMBOLS);
        assert!(symbols.all(|s| !s.contains("on_screen") && !s.contains("OnScreen")));
    }

    /// Guards against `KERNEL_JNI_SYMBOLS` drifting from the `fn` definitions
    /// above: every declared symbol must appear as an `fn <symbol>` in this
    /// file's own source.
    #[test]
    fn jni_symbols_match_declared_fns() {
        let src = include_str!("jni_kernel_bridge.rs");
        for sym in KERNEL_JNI_SYMBOLS {
            let needle = format!("fn {sym}<");
            assert!(
                src.contains(&needle),
                "KERNEL_JNI_SYMBOLS lists {sym:?} but no `fn {sym}<` found in jni_kernel_bridge.rs"
            );
        }
    }

    /// Every `native*` Kotlin call this file forwards must have a matching
    /// C ABI function in `kernel_c_api::KERNEL_C_SYMBOLS` (name after the
    /// `orbital_kernel_` prefix, camelCase → the JNI `native<Camel>` suffix).
    /// `orbital_kernel_free_string` is the one exempt C symbol: this bridge
    /// frees every C string internally (`take_c_string_as_jstring`) right
    /// after copying it into a `jstring`, so there is no JNI-exposed
    /// `nativeFreeString` for Kotlin to call.
    #[test]
    fn every_jni_symbol_forwards_a_c_abi_symbol() {
        let c_symbols = crate::kernel_c_api::KERNEL_C_SYMBOLS;
        // orbital_kernel_apply_server_response -> nativeApplyServerResponse
        fn native_suffix(c_symbol: &str) -> String {
            let rest = c_symbol.strip_prefix("orbital_kernel_").unwrap();
            let mut out = String::from("native");
            for part in rest.split('_') {
                let mut chars = part.chars();
                if let Some(first) = chars.next() {
                    out.push(first.to_ascii_uppercase());
                    out.extend(chars);
                }
            }
            out
        }
        for c_symbol in c_symbols {
            if *c_symbol == "orbital_kernel_free_string" {
                continue;
            }
            let expected = format!(
                "Java_generated_patterns_core_OrbitalKernelBridge_{}",
                native_suffix(c_symbol)
            );
            assert!(
                KERNEL_JNI_SYMBOLS.contains(&expected.as_str()),
                "no JNI forwarder for C ABI symbol {c_symbol:?} (expected {expected:?})"
            );
        }
    }
}
