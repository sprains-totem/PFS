//! JNI bridges for Android grants and authenticated offline previews.
#![cfg(target_os = "android")]

use anyhow::{Context, Result, ensure};
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{jboolean, jint, jlong, jstring},
};
use pfs_core::{
    grants::{GrantedIndex, GrantedItem},
    protocol,
};
use std::{
    collections::BTreeMap,
    ptr,
    sync::{Mutex, OnceLock},
};
mod offline;
mod online;

struct Sessions {
    next: i64,
    open: BTreeMap<i64, (bool, GrantedIndex)>,
}
static SESSIONS: OnceLock<Mutex<Sessions>> = OnceLock::new();

fn sessions() -> Result<std::sync::MutexGuard<'static, Sessions>> {
    SESSIONS
        .get_or_init(|| {
            Mutex::new(Sessions {
                next: 1,
                open: BTreeMap::new(),
            })
        })
        .lock()
        .map_err(|_| anyhow::anyhow!("INDEX_UNAVAILABLE"))
}

fn string(env: &mut JNIEnv, s: &JString) -> Result<String> {
    Ok(String::from(env.get_string(s)?))
}
fn throw(env: &mut JNIEnv, e: anyhow::Error) {
    // JVM exceptions raised by JNI are already pending.
    if !env.exception_check().unwrap_or(true) {
        let report = protocol::error_report(&e);
        let _ = env.throw_new(
            "java/lang/IllegalStateException",
            report["code"].as_str().unwrap_or("INDEX_UNAVAILABLE"),
        );
    }
}
fn output(env: &mut JNIEnv, value: Result<String>) -> jstring {
    match value.and_then(|s| Ok(env.new_string(s)?.into_raw())) {
        Ok(result) => result,
        Err(e) => {
            throw(env, e);
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_Core_describe(mut env: JNIEnv, _: JClass) -> jstring {
    output(
        &mut env,
        Ok(protocol::describe(
            "pfs-android",
            env!("CARGO_PKG_VERSION"),
            protocol::Formats::Vault,
            &[
                "granted_index",
                "metadata_page",
                "offline_bundle",
                "offline_range",
                "online_point_read",
                "online_offline_pin",
            ],
        )
        .to_string()),
    )
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_Core_create(mut env: JNIEnv, _: JClass) -> jlong {
    let result: Result<i64> = (|| {
        let mut sessions = sessions()?;
        ensure!(sessions.open.len() < 4, "INDEX_BUSY");
        let id = sessions.next;
        sessions.next = id.checked_add(1).context("INDEX_UNAVAILABLE")?;
        sessions.open.insert(id, (false, GrantedIndex::default()));
        Ok(id)
    })();
    match result {
        Ok(id) => id,
        Err(e) => {
            throw(&mut env, e);
            0
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_Core_append(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    uri: JString,
    name: JString,
    mime: JString,
    size: jlong,
    directory: jboolean,
) {
    let result: Result<()> = (|| {
        let item = GrantedItem {
            id: string(&mut env, &uri)?,
            name: string(&mut env, &name)?,
            mime: string(&mut env, &mime)?,
            size: u64::try_from(size).ok(),
            directory: directory != 0,
        };
        let mut sessions = sessions()?;
        let (sealed, index) = sessions.open.get_mut(&id).context("INDEX_CLOSED")?;
        ensure!(!*sealed, "INDEX_SEALED");
        index.insert(item)
    })();
    if let Err(e) = result {
        throw(&mut env, e);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_Core_page(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    search: JString,
    kind: JString,
    offset: jint,
    limit: jint,
) -> jstring {
    let result = (|| {
        let text = string(&mut env, &search)?;
        let kind = string(&mut env, &kind)?;
        let mut sessions = sessions()?;
        let (sealed, index) = sessions.open.get_mut(&id).context("INDEX_CLOSED")?;
        let page = index.page(
            &text,
            (!kind.is_empty()).then_some(kind.as_str()),
            offset.try_into()?,
            limit.try_into()?,
        )?;
        *sealed = true;
        Ok(serde_json::to_string(&page)?)
    })();
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_Core_close(_: JNIEnv, _: JClass, id: jlong) {
    if let Ok(mut sessions) = sessions() {
        sessions.open.remove(&id);
    }
}
