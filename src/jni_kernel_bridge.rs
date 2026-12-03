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

use crate::jni_util::{
    catch_panic, optional_cstring, required_cstring, string_to_jstring, take_c_string_as_jstring,
};
use crate::kernel_c_api::{
    orbital_kernel_apply_server_response, orbital_kernel_destroy, orbital_kernel_dispatch,
    orbital_kernel_frame, orbital_kernel_frame_pause, orbital_kernel_frame_resume,
    orbital_kernel_declare_topology, orbital_kernel_frames_since, orbital_kernel_free_string,
    orbital_kernel_mount_legs, orbital_kernel_plan_dispatch, orbital_kernel_plan_reseed, orbital_kernel_resync_leg, orbital_kernel_stateful_leg, orbital_kernel_get_state,
    orbital_kernel_init, orbital_kernel_init_error, orbital_kernel_last_error,
    orbital_kernel_post, orbital_kernel_run, orbital_kernel_take,
    orbital_kernel_mount, orbital_kernel_outstanding_strings, orbital_kernel_remount,
    orbital_kernel_resolve_rows, orbital_kernel_restore, orbital_kernel_seed,
    orbital_kernel_set_theme_mode, orbital_kernel_set_trait_on_screen, orbital_kernel_snapshot,
    orbital_kernel_tick, orbital_kernel_tick_count, orbital_language_install, orbital_refusal_of_answer, OrbitalKernelHandle,
};
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jlong, jstring};
use jni::{JNIEnv, JavaVM};
use std::ffi::{c_char, c_void, CStr};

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
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeTake",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeDispatch",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeApplyServerResponse",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeRestore",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeFramesSince",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeDeclareTopology",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativePlanDispatch",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeMountLegs",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativePlanReseed",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeRefusalOfAnswer",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeResyncLeg",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeStatefulLeg",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeTick",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeFrame",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeFramePause",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeFrameResume",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeTickCount",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeGetState",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSnapshot",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeResolveRows",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSetThemeMode",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSetTraitOnScreen",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeSeed",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeRemount",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeMount",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeLastError",
    "Java_generated_patterns_core_OrbitalKernelBridge_nativeOutstandingStrings",
];

fn handle_of(handle: jlong) -> *mut OrbitalKernelHandle {
    handle as *mut OrbitalKernelHandle
}

/// JNI entry: `OrbitalKernelBridge.nativeInitFromFile(path, clientId)`: [`nativeInit`] with the resolved schema read
/// from `path` on the native side, so a large program never becomes a JVM string. `0` on an unreadable file too.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInitFromFile<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
    client_id: JString<'local>,
) -> jlong {
    let outcome = catch_panic(|| {
        let path = required_cstring(&mut env, &path)?;
        let client = required_cstring(&mut env, &client_id)?;
        let schema = std::fs::read(path.to_str().ok()?).ok()?;
        let schema = std::ffi::CString::new(schema).ok()?;
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr()) };
        Some(handle as jlong)
    });
    outcome.ok().flatten().unwrap_or(0)
}

/// JNI entry: `OrbitalKernelBridge.nativeInit(resolvedSchemaJson, clientId)`.
/// Returns `0` (Kotlin reads this as `null`) on a null/invalid arg, a schema
/// that fails to parse/register, or a panic — there is no handle yet to
/// report `lastError` through.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeInit<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    resolved_schema_json: JString<'local>,
    client_id: JString<'local>,
) -> jlong {
    let outcome = catch_panic(|| {
        let schema = required_cstring(&mut env, &resolved_schema_json)?;
        let client = required_cstring(&mut env, &client_id)?;
        let handle = unsafe { orbital_kernel_init(schema.as_ptr(), client.as_ptr()) };
        Some(handle as jlong)
    });
    outcome.ok().flatten().unwrap_or(0)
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
    outcome.ok().flatten().unwrap_or(-1)
}

/// JNI entry: `OrbitalKernelBridge.nativeRun(handle, nowMs)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeRun<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    now_ms: jlong,
) {
    let _ = catch_panic(|| unsafe { orbital_kernel_run(handle_of(handle), now_ms.max(0) as u64) });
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
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeDispatch(handle, trait, entityId, event, payloadJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeDispatch<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    trait_name: JString<'local>,
    entity_id: JString<'local>,
    event: JString<'local>,
    payload_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let trait_name = required_cstring(&mut env, &trait_name)?;
        let event = required_cstring(&mut env, &event)?;
        let entity_id = optional_cstring(&mut env, &entity_id);
        let payload_json = optional_cstring(&mut env, &payload_json);
        let raw = unsafe {
            orbital_kernel_dispatch(
                handle_of(handle),
                trait_name.as_ptr(),
                entity_id
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
                event.as_ptr(),
                payload_json
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeApplyServerResponse(handle, responseJson, alreadyDeliveredJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeApplyServerResponse<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    response_json: JString<'local>,
    already_delivered_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let response_json = required_cstring(&mut env, &response_json)?;
        let already_delivered_json = optional_cstring(&mut env, &already_delivered_json);
        let raw = unsafe {
            orbital_kernel_apply_server_response(
                handle_of(handle),
                response_json.as_ptr(),
                already_delivered_json
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeRestore(handle, trait, entityId, snapshotJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeRestore<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    trait_name: JString<'local>,
    entity_id: JString<'local>,
    snapshot_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let trait_name = required_cstring(&mut env, &trait_name)?;
        let entity_id = optional_cstring(&mut env, &entity_id);
        let snapshot_json = required_cstring(&mut env, &snapshot_json)?;
        let raw = unsafe {
            orbital_kernel_restore(
                handle_of(handle),
                trait_name.as_ptr(),
                entity_id
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
                snapshot_json.as_ptr(),
            )
        };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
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
    let outcome = catch_panic(|| {
        let raw = unsafe { orbital_kernel_frames_since(handle_of(handle), since.max(0) as u64) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeDeclareTopology`: hold the topology the host's register answer declares.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeDeclareTopology<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    register_answer_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let register_answer_json = required_cstring(&mut env, &register_answer_json)?;
        let raw = unsafe { orbital_kernel_declare_topology(handle_of(handle), register_answer_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativePlanDispatch`: the `PlannedDispatch` JSON of a dispatch envelope.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativePlanDispatch<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    dispatch_wire_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let dispatch_wire_json = required_cstring(&mut env, &dispatch_wire_json)?;
        let raw = unsafe { orbital_kernel_plan_dispatch(handle_of(handle), dispatch_wire_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeMountLegs`: the mount legs the declared host is posted.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeMountLegs<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    legs_json: JString<'local>,
    stateful_legs_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let legs_json = required_cstring(&mut env, &legs_json)?;
        let stateful_legs_json = required_cstring(&mut env, &stateful_legs_json)?;
        let raw = unsafe { orbital_kernel_mount_legs(handle_of(handle), legs_json.as_ptr(), stateful_legs_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativePlanReseed`: the `ReseedPlan` JSON a `SESSION_ENDED` refusal calls for.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativePlanReseed<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    session_held_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let session_held_json = required_cstring(&mut env, &session_held_json)?;
        let raw = unsafe { orbital_kernel_plan_reseed(handle_of(handle), session_held_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeRefusalOfAnswer(status, body)`: the `RefusalWire` JSON the kernel reads a host's answer as.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeRefusalOfAnswer<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    status: jint,
    body: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let body = required_cstring(&mut env, &body)?;
        let raw = unsafe { orbital_refusal_of_answer(status as u32, body.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeStatefulLeg`: the leg as a host that holds the circuit state takes it.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeStatefulLeg<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    leg_json: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let leg_json = required_cstring(&mut env, &leg_json)?;
        let raw = unsafe { orbital_kernel_stateful_leg(handle_of(handle), leg_json.as_ptr()) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeResyncLeg(handle, session, since)`: the `$FRAMES` request that answers a frame resync.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeResyncLeg<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    session: JString<'local>,
    since: jlong,
) -> jstring {
    let outcome = catch_panic(|| {
        let session = required_cstring(&mut env, &session)?;
        let raw = unsafe { orbital_kernel_resync_leg(handle_of(handle), session.as_ptr(), since.max(0) as u64) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeTick(handle, trait, tick, entityId)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeTick<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    trait_name: JString<'local>,
    tick_name: JString<'local>,
    entity_id: JString<'local>,
) -> jstring {
    let outcome = catch_panic(|| {
        let trait_name = required_cstring(&mut env, &trait_name)?;
        let tick_name = required_cstring(&mut env, &tick_name)?;
        let entity_id = optional_cstring(&mut env, &entity_id);
        let raw = unsafe {
            orbital_kernel_tick(
                handle_of(handle),
                trait_name.as_ptr(),
                tick_name.as_ptr(),
                entity_id
                    .as_deref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeFrame(handle, nowMs)`. Null when no tick fired.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeFrame<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    now_ms: jlong,
) -> jstring {
    let outcome = catch_panic(|| {
        let raw = unsafe { orbital_kernel_frame(handle_of(handle), now_ms.max(0) as u64) };
        Some(unsafe { take_c_string_as_jstring(&mut env, raw, orbital_kernel_free_string) })
    });
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
}

/// JNI entry: `OrbitalKernelBridge.nativeFramePause(handle)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeFramePause<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = catch_panic(|| unsafe { orbital_kernel_frame_pause(handle_of(handle)) });
}

/// JNI entry: `OrbitalKernelBridge.nativeFrameResume(handle)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeFrameResume<
    'local,
>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = catch_panic(|| unsafe { orbital_kernel_frame_resume(handle_of(handle)) });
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

/// JNI entry: `OrbitalKernelBridge.nativeTickCount(handle)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeTickCount<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    catch_panic(|| unsafe { orbital_kernel_tick_count(handle_of(handle)) }).unwrap_or(0)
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
        let entity_id = optional_cstring(&mut env, &entity_id);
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
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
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
    outcome.unwrap_or(std::ptr::null_mut())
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
    outcome.ok().flatten().unwrap_or(std::ptr::null_mut())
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
    let _ = catch_panic(|| {
        let mode = required_cstring(&mut env, &mode)?;
        unsafe { orbital_kernel_set_theme_mode(handle_of(handle), mode.as_ptr()) };
        Some(())
    });
}

/// JNI entry: `OrbitalKernelBridge.nativeSetTraitOnScreen(handle, traitName, onScreen)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeSetTraitOnScreen<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    trait_name: JString<'local>,
    on_screen: jboolean,
) {
    let _ = catch_panic(|| {
        let trait_name = required_cstring(&mut env, &trait_name)?;
        unsafe {
            orbital_kernel_set_trait_on_screen(
                handle_of(handle),
                trait_name.as_ptr(),
                on_screen != 0,
            )
        };
        Some(())
    });
}

/// JNI entry: `OrbitalKernelBridge.nativeSeed(handle, entityType, rowsJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeSeed<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    entity_type: JString<'local>,
    rows_json: JString<'local>,
) {
    let _ = catch_panic(|| {
        let entity_type = required_cstring(&mut env, &entity_type)?;
        let rows_json = required_cstring(&mut env, &rows_json)?;
        unsafe { orbital_kernel_seed(handle_of(handle), entity_type.as_ptr(), rows_json.as_ptr()) };
        Some(())
    });
}

/// JNI entry: `OrbitalKernelBridge.nativeRemount(handle, traitsJson)`.
#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeMount<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    traits_json: JString<'local>,
) {
    let _ = catch_panic(|| {
        let traits_json = required_cstring(&mut env, &traits_json)?;
        unsafe { orbital_kernel_mount(handle_of(handle), traits_json.as_ptr()) };
        Some(())
    });
}

#[no_mangle]
pub extern "system" fn Java_generated_patterns_core_OrbitalKernelBridge_nativeRemount<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    traits_json: JString<'local>,
) {
    let _ = catch_panic(|| {
        let traits_json = required_cstring(&mut env, &traits_json)?;
        unsafe { orbital_kernel_remount(handle_of(handle), traits_json.as_ptr()) };
        Some(())
    });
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
    use super::KERNEL_JNI_SYMBOLS;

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
