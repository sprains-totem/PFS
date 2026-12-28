use super::*;
use jni::{
    objects::{JByteArray, JObject},
    sys::jbyteArray,
};
use pfs_core::vault::offline::{MAX_BUNDLE_BYTES, MAX_OFFLINE_READ, OfflineSession, verify_bundle};
use std::path::Path;
use zeroize::Zeroizing;

struct Previews {
    next: i64,
    open: BTreeMap<i64, OfflineSession>,
}
static PREVIEWS: OnceLock<Mutex<Previews>> = OnceLock::new();
fn previews() -> Result<std::sync::MutexGuard<'static, Previews>> {
    PREVIEWS
        .get_or_init(|| {
            Mutex::new(Previews {
                next: 1,
                open: BTreeMap::new(),
            })
        })
        .lock()
        .map_err(|_| anyhow::anyhow!("OFFLINE_UNAVAILABLE"))
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_maxBundleBytes(_: JNIEnv, _: JClass) -> jlong {
    MAX_BUNDLE_BYTES as jlong
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_verify(
    mut env: JNIEnv,
    _: JClass,
    path: JString,
    code: JString,
    signal: JObject,
) {
    let result: Result<()> = (|| {
        let path = string(&mut env, &path)?;
        let code = string(&mut env, &code)?;
        verify_bundle(Path::new(&path), &code, || {
            env.call_method(&signal, "throwIfCanceled", "()V", &[])?;
            Ok(())
        })
    })();
    if let Err(e) = result {
        throw(&mut env, e);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_open(
    mut env: JNIEnv,
    _: JClass,
    path: JString,
    code: JString,
    key: JByteArray,
) -> jlong {
    let result = (|| {
        ensure!(env.get_array_length(&key)? == 130, "INVALID_RECOVERY_KEY");
        let key = Zeroizing::new(env.convert_byte_array(&key)?);
        let path = string(&mut env, &path)?;
        let code = string(&mut env, &code)?;
        let session = OfflineSession::open(Path::new(&path), &code, &key)?;
        let mut previews = previews()?;
        ensure!(previews.open.len() < 2, "OFFLINE_BUSY");
        let id = previews.next;
        previews.next = id.checked_add(1).context("OFFLINE_UNAVAILABLE")?;
        previews.open.insert(id, session);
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
extern "system" fn Java_org_pfs_mobile_OfflineCore_summary(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jstring {
    let result = (|| {
        Ok(previews()?
            .open
            .get(&id)
            .context("OFFLINE_LOCKED")?
            .summary()
            .to_string())
    })();
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_page(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    search: JString,
    kind: JString,
    offset: jint,
    limit: jint,
) -> jstring {
    let result = (|| {
        let search = string(&mut env, &search)?;
        let kind = string(&mut env, &kind)?;
        Ok(previews()?
            .open
            .get(&id)
            .context("OFFLINE_LOCKED")?
            .page(
                &search,
                (!kind.is_empty()).then_some(kind.as_str()),
                offset.try_into()?,
                limit.try_into()?,
            )?
            .to_string())
    })();
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_read(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    asset: JString,
    offset: jlong,
    count: jint,
) -> jbyteArray {
    let result = (|| {
        let asset = string(&mut env, &asset)?;
        ensure!(
            (0..=MAX_OFFLINE_READ as jint).contains(&count),
            "REQUEST_TOO_LARGE"
        );
        let bytes = Zeroizing::new(previews()?.open.get(&id).context("OFFLINE_LOCKED")?.read(
            &asset,
            offset.try_into()?,
            count.try_into()?,
        )?);
        Ok(env.byte_array_from_slice(&bytes)?.into_raw())
    })();
    match result {
        Ok(bytes) => bytes,
        Err(e) => {
            throw(&mut env, e);
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OfflineCore_close(_: JNIEnv, _: JClass, id: jlong) {
    if let Ok(mut previews) = previews() {
        previews.open.remove(&id);
    }
}
