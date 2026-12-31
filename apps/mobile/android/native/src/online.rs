//! Holds decrypted catalogs in memory. HTTPS and its authorization stay in Android.
use super::*;
use jni::{
    objects::{JByteArray, JObject, JValue},
    sys::jbyteArray,
};
use pfs_core::vault::{
    offline::{MAX_BUNDLE_MANIFEST, MAX_OFFLINE_READ},
    online::{MAX_ONLINE_PIN, MAX_ONLINE_WHOLE, OnlinePin, OnlineSession},
};
use std::sync::Arc;
use zeroize::Zeroizing;

type Readers = (i64, BTreeMap<i64, Arc<OnlineSession>>);
static READERS: OnceLock<Mutex<Readers>> = OnceLock::new();

fn readers() -> Result<std::sync::MutexGuard<'static, Readers>> {
    READERS
        .get_or_init(|| Mutex::new((1, BTreeMap::new())))
        .lock()
        .map_err(|_| anyhow::anyhow!("ONLINE_UNAVAILABLE"))
}

fn reader(id: jlong) -> Result<Arc<OnlineSession>> {
    readers()?.1.get(&id).cloned().context("ONLINE_LOCKED")
}

fn parse_pin(env: &mut JNIEnv, data: &JByteArray, code: &JString) -> Result<OnlinePin> {
    ensure!(
        env.get_array_length(data)? as u64 <= MAX_ONLINE_PIN,
        "INVALID_ONLINE_PIN"
    );
    let code = string(env, code)?;
    OnlinePin::from_trust_code(&env.convert_byte_array(data)?, &code)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_pin(
    mut env: JNIEnv,
    _: JClass,
    data: JByteArray,
    code: JString,
) -> jstring {
    let result = parse_pin(&mut env, &data, &code).and_then(|pin| Ok(serde_json::to_string(&pin)?));
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_open(
    mut env: JNIEnv,
    _: JClass,
    data: JByteArray,
    code: JString,
    header: JByteArray,
    manifest: JByteArray,
    material: JByteArray,
) -> jlong {
    let result = (|| -> Result<i64> {
        let pin = parse_pin(&mut env, &data, &code)?;
        ensure!(
            env.get_array_length(&header)? <= 4096
                && env.get_array_length(&manifest)? as u64 <= MAX_BUNDLE_MANIFEST
                && env.get_array_length(&material)? == 130,
            "ONLINE_DESCRIPTOR_LIMIT"
        );
        let key = Zeroizing::new(env.convert_byte_array(&material)?);
        let s = OnlineSession::open(
            &pin,
            &env.convert_byte_array(&header)?,
            &env.convert_byte_array(&manifest)?,
            &key,
        )?;
        let mut all = readers()?;
        ensure!(all.1.len() < 2, "ONLINE_BUSY");
        let id = all.0;
        all.0 = id.checked_add(1).context("ONLINE_UNAVAILABLE")?;
        all.1.insert(id, Arc::new(s));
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
extern "system" fn Java_org_pfs_mobile_OnlineCore_summary(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jstring {
    output(&mut env, reader(id).map(|s| s.summary().to_string()))
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_page(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    query: JString,
    kind: JString,
    offset: jint,
    limit: jint,
) -> jstring {
    let result = (|| {
        let query = string(&mut env, &query)?;
        let kind = string(&mut env, &kind)?;
        Ok(reader(id)?
            .page(
                &query,
                (!kind.is_empty()).then_some(kind.as_str()),
                offset.try_into()?,
                limit.try_into()?,
            )?
            .to_string())
    })();
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_descriptor(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    asset: JString,
) -> jstring {
    let result = (|| {
        let asset = string(&mut env, &asset)?;
        let s = reader(id)?;
        let obj = s.object(&asset)?;
        Ok(serde_json::json!({"generation": obj.generation, "bytes": obj.cipher_size}).to_string())
    })();
    output(&mut env, result)
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_offlineDescriptor(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    asset: JString,
) -> jbyteArray {
    let result = (|| {
        let asset = string(&mut env, &asset)?;
        let descriptor = reader(id)?.offline_descriptor(&asset)?;
        Ok(env.byte_array_from_slice(&descriptor)?.into_raw())
    })();
    result.unwrap_or_else(|e| {
        throw(&mut env, e);
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_read(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    asset: JString,
    offset: jlong,
    len: jint,
    source: JObject,
) -> jbyteArray {
    let result = (|| {
        let asset = string(&mut env, &asset)?;
        ensure!(
            (0..=MAX_OFFLINE_READ as jint).contains(&len),
            "REQUEST_TOO_LARGE"
        );
        let bytes = Zeroizing::new(reader(id)?.read(
            &asset,
            offset.try_into()?,
            len as usize,
            |_, off, out| {
                let reply = env
                    .call_method(
                        &source,
                        "range",
                        "(JI)[B",
                        &[
                            JValue::Long(off.try_into()?),
                            JValue::Int(out.len().try_into()?),
                        ],
                    )?
                    .l()?;
                ensure!(!reply.is_null(), "INVALID_RANGE_RESPONSE");
                let reply = JByteArray::from(reply);
                ensure!(
                    env.get_array_length(&reply)? == out.len() as jint,
                    "INVALID_RANGE_RESPONSE"
                );
                let bytes = env.convert_byte_array(&reply)?;
                env.delete_local_ref(reply)?;
                out.copy_from_slice(&bytes);
                Ok(())
            },
        )?);
        Ok(env.byte_array_from_slice(&bytes)?.into_raw())
    })();
    result.unwrap_or_else(|e| {
        throw(&mut env, e);
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_readWhole(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    asset: JString,
    offset: jlong,
    len: jint,
    limit: jlong,
    whole: JByteArray,
) -> jbyteArray {
    let result = (|| {
        let asset = string(&mut env, &asset)?;
        let s = reader(id)?;
        let limit = u64::try_from(limit)?.min(MAX_ONLINE_WHOLE);
        let size = env.get_array_length(&whole)? as u64;
        ensure!(size <= limit, "WHOLE_OBJECT_LIMIT");
        ensure!(size == s.object(&asset)?.cipher_size, "INTEGRITY_FAILED");
        let bytes = Zeroizing::new(s.read_whole(
            &asset,
            offset.try_into()?,
            len.try_into()?,
            limit,
            &env.convert_byte_array(&whole)?,
        )?);
        Ok(env.byte_array_from_slice(&bytes)?.into_raw())
    })();
    result.unwrap_or_else(|e| {
        throw(&mut env, e);
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
extern "system" fn Java_org_pfs_mobile_OnlineCore_close(_: JNIEnv, _: JClass, id: jlong) {
    if let Ok(mut all) = readers() {
        all.1.remove(&id);
    }
}
