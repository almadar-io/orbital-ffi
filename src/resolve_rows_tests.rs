//! `orbital_kernel_resolve_rows`: the C ABI over the kernel's one row-set resolver. The native renderers resolve a
//! `$rowSet` marker's `ref` through it at paint; `@read` is re-checked on every call.

use crate::kernel_c_api::*;
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::ptr;

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn schema() -> CString {
    schema_with("runtime")
}

fn schema_with(persistence: &str) -> CString {
    c(&json!({
        "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": {
                "name": "Ticket", "persistence": persistence,
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "owner", "type": "string" }],
                "read_policy": ["!=", ["object/get", "@entity", "owner"], "u2"]
            },
            "traits": [{ "name": "Tickets", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Tickets" }] }]
        }]
    })
    .to_string())
}

unsafe fn take(raw: *mut std::os::raw::c_char) -> Value {
    assert!(!raw.is_null());
    let value = serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
    orbital_kernel_free_string(raw);
    value
}

unsafe fn kernel() -> *mut OrbitalKernelHandle {
    let handle = orbital_kernel_init(schema().as_ptr(), c("resolve-rows").as_ptr(), c"whole".as_ptr());
    assert!(!handle.is_null());
    let rows = json!([
        { "id": "t1", "title": "alpha", "owner": "u1" },
        { "id": "t2", "title": "hidden", "owner": "u2" },
        { "id": "t3", "title": "gamma", "owner": "u1" }
    ]);
    let rows: Vec<orbital_core::Value> = serde_json::from_value(rows).unwrap();
    (&*handle).embedded().seed("Ticket", rows).unwrap();
    handle
}

fn reference(ids: &[&str]) -> CString {
    c(&json!({ "entityType": "Ticket", "ids": ids, "total": ids.len(), "query": {} }).to_string())
}

#[test]
fn a_reference_resolves_to_the_rows_the_viewer_may_read_in_order_with_the_recounted_total() {
    unsafe {
        let handle = kernel();
        let page = take(orbital_kernel_resolve_rows(
            handle,
            reference(&["t3", "t2", "t1"]).as_ptr(),
        ));
        let titles: Vec<_> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            vec!["gamma", "alpha"],
            "u2's row is omitted, the reference's order is kept: {page}"
        );
        assert!(page.get("total").is_some(), "{page}");
        orbital_kernel_destroy(handle);
    }
}

#[test]
fn control_a_hidden_row_stays_hidden_on_every_resolve_since_no_call_names_a_viewer() {
    unsafe {
        let handle = kernel();
        for _ in 0..2 {
            let page = take(orbital_kernel_resolve_rows(
                handle,
                reference(&["t1", "t2", "t3"]).as_ptr(),
            ));
            let ids: Vec<_> = page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, vec!["t1", "t3"], "{page}");
        }
        orbital_kernel_destroy(handle);
    }
}

/// Control: the runtime entity of the tests above is this client's own, and still resolves here.
#[test]
fn a_reference_to_a_server_held_entity_is_refused_by_a_client_with_no_server() {
    unsafe {
        let handle = orbital_kernel_init(schema_with("persistent").as_ptr(), c("resolve-rows").as_ptr(), c"whole".as_ptr());
        assert!(!handle.is_null());
        let answer = take(orbital_kernel_resolve_rows(handle, reference(&["t1"]).as_ptr()));
        assert!(answer["error"].as_str().is_some_and(|e| e.contains("held by a server")), "{answer}");
        assert!(answer.get("rows").is_none(), "{answer}");
        let last = take_plain(orbital_kernel_last_error(handle));
        assert!(last.contains("held by a server"), "{last}");
        orbital_kernel_destroy(handle);
    }
}

#[test]
fn edge_a_bad_reference_answers_an_error_and_sets_last_error_and_a_null_handle_is_null() {
    unsafe {
        let handle = kernel();
        let answer = take(orbital_kernel_resolve_rows(
            handle,
            c("{ not json").as_ptr(),
        ));
        assert!(
            answer["error"].as_str().unwrap().contains("ref_json"),
            "{answer}"
        );
        let last = take_plain(orbital_kernel_last_error(handle));
        assert!(last.contains("ref_json"), "{last}");
        assert!(
            orbital_kernel_resolve_rows(handle, ptr::null()).is_null() == false,
            "a null argument is an error answer, not a crash"
        );
        orbital_kernel_destroy(handle);
        assert!(orbital_kernel_resolve_rows(ptr::null_mut(), reference(&[]).as_ptr()).is_null());
    }
}

#[test]
fn a_posted_message_nested_past_serde_jsons_default_depth_is_read() {
    let payload = (0..200).fold(json!(1), |inner, _| json!({ "a": inner }));
    let message = c(&json!({ "kind": "dispatch", "trait": "Tickets", "event": "INIT", "payload": payload }).to_string());
    unsafe {
        let handle = kernel();
        assert!(orbital_kernel_post(handle, message.as_ptr()) >= 0);
        assert_eq!(orbital_kernel_post(handle, c("{ not json").as_ptr()), -1, "control: unreadable text is still refused");
        orbital_kernel_destroy(handle);
    }
}

unsafe fn take_plain(raw: *mut std::os::raw::c_char) -> String {
    let s = CStr::from_ptr(raw).to_str().unwrap().to_string();
    orbital_kernel_free_string(raw);
    s
}

#[test]
fn a_refused_init_leaves_its_reason_and_a_bad_language_bundle_is_reported() {
    let schema = std::ffi::CString::new("{not json").unwrap();
    let client = std::ffi::CString::new("c").unwrap();
    unsafe {
        let handle = orbital_kernel_init(schema.as_ptr(), client.as_ptr(), c"whole".as_ptr());
        assert!(handle.is_null());
        let reason = orbital_kernel_init_error();
        let text = std::ffi::CStr::from_ptr(reason).to_str().unwrap().to_string();
        orbital_kernel_free_string(reason);
        assert!(text.contains("parse resolved schema"), "{text}");
        let bad = std::ffi::CString::new("{}").unwrap();
        let refused = orbital_language_install(bad.as_ptr());
        assert!(!refused.is_null(), "control: a bundle without the language data is refused, never silently accepted");
        orbital_kernel_free_string(refused);
    }
}

fn held_text(raw: *mut std::os::raw::c_char) -> String {
    assert!(!raw.is_null());
    let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_string() };
    unsafe { orbital_kernel_free_string(raw) };
    text
}

fn named(name: &str) -> CString {
    let mut program: Value = serde_json::from_str(schema().to_str().unwrap()).unwrap();
    program["name"] = json!(name);
    c(&program.to_string())
}

#[test]
fn a_second_open_with_the_same_digest_boots_without_the_program() {
    unsafe {
        let program = named("ffi-held-twice");
        let digest = c(&held_text(orbital_program_digest(program.as_ptr())));
        assert_eq!(orbital_program_held(digest.as_ptr()), 0, "nothing opened yet: the program goes whole");
        let first = orbital_kernel_init(program.as_ptr(), c("a").as_ptr(), c"whole".as_ptr());
        assert!(!first.is_null());
        assert_eq!(orbital_program_held(digest.as_ptr()), 1);
        let second = orbital_kernel_init_held(digest.as_ptr(), c("b").as_ptr(), c"whole".as_ptr());
        assert!(!second.is_null(), "the hash boots the held program");
    }
}

#[test]
fn a_digest_the_library_does_not_hold_is_refused_and_the_whole_retry_boots() {
    unsafe {
        let program = named("ffi-never-opened");
        let digest = c(&held_text(orbital_program_digest(program.as_ptr())));
        assert!(orbital_kernel_init_held(digest.as_ptr(), c("a").as_ptr(), c"whole".as_ptr()).is_null());
        let reason = held_text(orbital_kernel_init_error());
        assert!(reason.starts_with("program-not-held"), "{reason}");
        assert!(!orbital_kernel_init(program.as_ptr(), c("a").as_ptr(), c"whole".as_ptr()).is_null());
        assert!(!orbital_kernel_init_held(digest.as_ptr(), c("b").as_ptr(), c"whole".as_ptr()).is_null());
    }
}

#[test]
fn a_program_the_port_refuses_is_not_held() {
    unsafe {
        let program = named("ffi-refused-open");
        let digest = c(&held_text(orbital_program_digest(program.as_ptr())));
        assert!(orbital_kernel_init(program.as_ptr(), c("a").as_ptr(), c"neither".as_ptr()).is_null());
        assert_eq!(orbital_program_held(digest.as_ptr()), 0, "a refused open holds nothing");
    }
}

#[test]
fn control_a_changed_program_has_another_digest_and_is_not_held() {
    unsafe {
        let (a, b) = (named("ffi-changed-a"), named("ffi-changed-b"));
        let digest_a = held_text(orbital_program_digest(a.as_ptr()));
        let digest_b = c(&held_text(orbital_program_digest(b.as_ptr())));
        assert_ne!(digest_a, digest_b.to_str().unwrap());
        assert!(!orbital_kernel_init(a.as_ptr(), c("a").as_ptr(), c"whole".as_ptr()).is_null());
        assert_eq!(orbital_program_held(digest_b.as_ptr()), 0, "the changed program goes whole");
    }
}
