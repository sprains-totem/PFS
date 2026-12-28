//! S3 protocol sessions for immutable ciphertext. Each session is pinned to a
//! local request, a storage scope and the exact bytes originally dispatched.
use super::*;
use pfs_core::{Stamp, private_dir};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

const MIB: u64 = 1024 * 1024;
const BASE_PART: u64 = 8 * MIB;
pub(super) const THRESHOLD: u64 = 16 * MIB;
const MAX_PARTS: u32 = 10_000;
const MAX_SIZE: u64 = 5 * 1024 * 1024 * MIB;
const MAX_XML: u64 = 4 * MIB;
const PAGE_SIZE: u32 = 1000;

#[derive(Serialize, Default)]
pub(super) struct Capabilities {
    pub(super) supported: bool,
    residual: Vec<String>,
    errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    size: u64,
    etag: String,
}

fn field<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Result<&'a str> {
    let mut fields = node.children().filter(|n| n.has_tag_name(name));
    let value = fields
        .next()
        .and_then(|n| n.text())
        .context("INVALID_MULTIPART_XML")?;
    ensure!(fields.next().is_none(), "INVALID_MULTIPART_XML");
    Ok(value)
}

fn xml(file: &mut File) -> Result<String> {
    ensure!(file.metadata()?.len() <= MAX_XML, "INVALID_MULTIPART_XML");
    file.rewind()?;
    let mut text = String::new();
    file.take(MAX_XML + 1).read_to_string(&mut text)?;
    Ok(text)
}

// Treat the ETag as an opaque server-issued part reference. Restrict characters
// before interpolating it into the completion document or persisting evidence.
fn etag(value: &str) -> Result<&str> {
    ensure!(
        (3..=1024).contains(&value.len())
            && value.starts_with('"')
            && value.ends_with('"')
            && value[1..value.len() - 1]
                .bytes()
                .all(|c| { c.is_ascii_graphic() && !b"<>&\"".contains(&c) }),
        "INVALID_PART_ETAG"
    );
    Ok(value)
}

fn upload_ref(value: &str) -> Result<&str> {
    ensure!(
        (1..=4096).contains(&value.len()) && value.bytes().all(|c| c.is_ascii_graphic()),
        "INVALID_MULTIPART_SESSION"
    );
    Ok(value)
}

impl Remote {
    fn start_upload(&self, key: &str) -> Result<String> {
        let mut body = tempfile::tempfile()?;
        let response = self.call(
            &self.query_url(key, &[("uploads", "")])?,
            "POST",
            &[
                "Content-Type: application/octet-stream".into(),
                "Content-Length: 0".into(),
            ],
            None,
            &body,
            MAX_XML,
        )?;
        ensure!(response.status == 200, "WRITE_UNKNOWN");
        let text = xml(&mut body)?;
        let doc = roxmltree::Document::parse(&text).context("WRITE_UNKNOWN")?;
        let root = doc.root_element();
        ensure!(
            root.has_tag_name("InitiateMultipartUploadResult")
                && field(root, "Key")? == self.prefixed(key),
            "INVALID_MULTIPART_SESSION"
        );
        Ok(upload_ref(field(root, "UploadId")?)?.to_owned())
    }

    fn upload_part(&self, key: &str, upload: &str, number: u32, input: &Path) -> Result<String> {
        let number = number.to_string();
        let response = self.call(
            &self.query_url(key, &[("partNumber", &number), ("uploadId", upload)])?,
            "PUT",
            &["Content-Type: application/octet-stream".into()],
            Some(input),
            &tempfile::tempfile()?,
            MAX_XML,
        )?;
        ensure!(response.status == 200, "WRITE_UNKNOWN");
        Ok(etag(response.header("etag").context("INVALID_PART_ETAG")?)?.to_owned())
    }

    fn list_parts(&self, key: &str, upload: &str) -> Result<BTreeMap<u32, Part>> {
        let mut marker = 0;
        let mut parts = BTreeMap::new();
        loop {
            let mut body = tempfile::tempfile()?;
            let response = self.call(
                &self.query_url(
                    key,
                    &[
                        ("uploadId", upload),
                        ("max-parts", &PAGE_SIZE.to_string()),
                        ("part-number-marker", &marker.to_string()),
                    ],
                )?,
                "GET",
                &[],
                None,
                &body,
                MAX_XML,
            )?;
            ensure!(response.status == 200, "INVALID_MULTIPART_LIST");
            let text = xml(&mut body)?;
            let doc = roxmltree::Document::parse(&text).context("INVALID_MULTIPART_XML")?;
            let root = doc.root_element();
            ensure!(
                root.has_tag_name("ListPartsResult")
                    && field(root, "Key")? == self.prefixed(key)
                    && field(root, "UploadId")? == upload,
                "INVALID_MULTIPART_LIST"
            );
            let mut last = marker;
            for (count, entry) in root
                .children()
                .filter(|n| n.has_tag_name("Part"))
                .enumerate()
            {
                let number: u32 = field(entry, "PartNumber")?
                    .parse()
                    .context("INVALID_MULTIPART_LIST")?;
                let size: u64 = field(entry, "Size")?
                    .parse()
                    .context("INVALID_MULTIPART_LIST")?;
                ensure!(
                    number > last && number <= MAX_PARTS && size > 0 && count < PAGE_SIZE as usize,
                    "INVALID_MULTIPART_LIST"
                );
                let tag = etag(field(entry, "ETag")?)?.to_owned();
                parts.insert(number, Part { size, etag: tag });
                last = number;
            }
            match field(root, "IsTruncated")? {
                "false" => return Ok(parts),
                "true" => {
                    let next: u32 = field(root, "NextPartNumberMarker")?
                        .parse()
                        .context("INVALID_MULTIPART_LIST")?;
                    ensure!(
                        next == last && next > marker && next < MAX_PARTS,
                        "INVALID_MULTIPART_LIST"
                    );
                    marker = next;
                }
                _ => bail!("INVALID_MULTIPART_LIST"),
            }
        }
    }

    fn finish_upload(&self, key: &str, upload: &str, parts: &BTreeMap<u32, Part>) -> Result<()> {
        ensure!(!parts.is_empty(), "MULTIPART_INCOMPLETE");
        let mut input = transfer::scratch()?;
        writeln!(input, "<CompleteMultipartUpload>")?;
        for (number, part) in parts {
            writeln!(
                input,
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                etag(&part.etag)?
            )?;
        }
        writeln!(input, "</CompleteMultipartUpload>")?;
        input.flush()?;
        let mut body = tempfile::tempfile()?;
        let response = self.call(
            &self.query_url(key, &[("uploadId", upload)])?,
            "POST",
            &[
                "Content-Type: application/xml".into(),
                "If-None-Match: *".into(),
            ],
            Some(input.path()),
            &body,
            MAX_XML,
        )?;
        ensure!(response.status == 200, "WRITE_UNKNOWN");
        let text = xml(&mut body)?;
        let doc = roxmltree::Document::parse(&text).context("WRITE_UNKNOWN")?;
        let root = doc.root_element();
        // S3 can return a 200 status and then report an error in the XML.
        ensure!(
            root.has_tag_name("CompleteMultipartUploadResult")
                && field(root, "Key")? == self.prefixed(key),
            "WRITE_UNKNOWN"
        );
        etag(field(root, "ETag")?)?;
        Ok(())
    }

    fn abort_probe(&self, key: &str, upload: &str) -> Result<()> {
        let response = self.call(
            &self.query_url(key, &[("uploadId", upload)])?,
            "DELETE",
            &[],
            None,
            &tempfile::tempfile()?,
            MAX_XML,
        )?;
        ensure!(response.status == 204, "PROBE_ABORT_UNKNOWN");
        Ok(())
    }
}

fn probe_upload(
    s3: &Remote,
    key: &str,
    input: &Path,
    expected: &str,
    occupied: bool,
) -> Result<()> {
    let upload = s3.start_upload(key)?;
    let run = (|| -> Result<()> {
        let tag = s3.upload_part(key, &upload, 1, input)?;
        let parts = s3.list_parts(key, &upload)?;
        ensure!(
            parts
                == BTreeMap::from([(
                    1,
                    Part {
                        size: fs::metadata(input)?.len(),
                        etag: tag
                    }
                )]),
            "MULTIPART_PART_MISMATCH"
        );
        let finished = s3.finish_upload(key, &upload, &parts);
        if occupied {
            ensure!(
                finished.is_err_and(|e| e.to_string() == "PRECONDITION_FAILED"),
                "MULTIPART_CONDITION_UNVERIFIED"
            );
        } else {
            finished?;
        }
        check_readback(s3, key, expected)
    })();
    if occupied || run.is_err() {
        // Only the temporary session created by this probe may be aborted.
        // The object, including a possibly occupied object, remains untouched.
        let _ = s3.abort_probe(key, &upload);
    }
    run
}

pub(super) fn probe(s3: &Remote) -> Result<Capabilities> {
    let mut report = Capabilities::default();
    let mut input = transfer::scratch()?;
    input.write_all(b"pfs-multipart-canary")?;
    let mut other = transfer::scratch()?;
    other.write_all(b"distinct-ciphertext-for-occupied-probe")?;
    let name = format!("probe/{}.bin", id());
    let expected = digest(b"pfs-multipart-canary");
    report.residual.push(name.clone());
    let result = probe_upload(s3, &name, input.path(), &expected, false)
        .and_then(|_| probe_upload(s3, &name, other.path(), &expected, true));
    match result {
        Ok(()) => report.supported = true,
        Err(e) => report.errors.push(e.to_string()),
    }
    Ok(report)
}

pub(super) fn needed(store: &dyn Store, size: u64) -> bool {
    store.multipart_s3().is_some() && size >= THRESHOLD
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    schema: u32,
    plugin_api: u32,
    scope: String,
    key: String,
    length: u64,
    hash: String,
    part_size: u64,
}

fn layout(size: u64) -> Result<(u64, u32)> {
    ensure!(
        (THRESHOLD..=MAX_SIZE).contains(&size),
        "INVALID_MULTIPART_LENGTH"
    );
    let part_size = BASE_PART.max(size.div_ceil(u64::from(MAX_PARTS)).div_ceil(MIB) * MIB);
    let count = size.div_ceil(part_size) as u32;
    ensure!((1..=MAX_PARTS).contains(&count), "INVALID_MULTIPART_LENGTH");
    Ok((part_size, count))
}

fn record<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    publish(path, |file| Ok(serde_json::to_writer(file, value)?))
}

fn load<T: serde::de::DeserializeOwned>(path: &Path, cap: u64) -> Result<Option<T>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let stamp = Stamp::at(path)?;
    ensure!(stamp.size <= cap, "INVALID_MULTIPART_STATE");
    let mut file = stamp.open(path)?;
    let value = serde_json::from_reader((&mut file).take(cap + 1))?;
    stamp.check(path, &file)?;
    Ok(Some(value))
}

struct State {
    base: PathBuf,
    _lock: File,
}
impl State {
    fn open(root: &Path, ticket: &Ticket) -> Result<Self> {
        let name = digest(ticket.key.as_bytes());
        let dir = safe_child(root, Path::new(&format!("multipart/{name}")))?;
        let base = private_dir(&dir)?;
        ensure!(
            fs::metadata(&base)?.mode() & 0o077 == 0,
            "INSECURE_TRANSFER_HOME"
        );
        // Persist the newly created path before initiating any remote operation.
        File::open(base.parent().context("INVALID_PATH")?)?.sync_all()?;
        File::open(root)?.sync_all()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(base.join("session.lock"))?;
        ensure!(lock.metadata()?.is_file(), "INVALID_MULTIPART_STATE");
        lock.try_lock().context("MULTIPART_BUSY")?;
        let path = safe_child(&base, Path::new("ticket.json"))?;
        if !path.try_exists()? {
            record(&path, ticket)?;
        }
        ensure!(
            load::<Ticket>(&path, 8192)?.as_ref() == Some(ticket),
            "MULTIPART_BINDING_CHANGED"
        );
        Ok(Self { base, _lock: lock })
    }

    fn session(&self, s3: &Remote, key: &str) -> Result<String> {
        let path = safe_child(&self.base, Path::new("session.json"))?;
        if let Some(upload) = load::<String>(&path, 8192)? {
            upload_ref(&upload)?;
            return Ok(upload);
        }
        // A failed initiation may be an orphaned session without any parts.
        // Its ID cannot be recovered from an ambiguous bucket listing.
        self.event("start", &json!({}))?;
        let upload = s3.start_upload(key)?;
        record(&path, &upload)?;
        Ok(upload)
    }

    fn event(&self, stage: &str, facts: &Value) -> Result<()> {
        let path = safe_child(&self.base, Path::new(&format!("{}-{}.json", stage, id())))?;
        record(&path, &json!({"time":pfs_core::now(),"facts":facts}))
    }

    fn part_path(&self, n: u32) -> Result<PathBuf> {
        safe_child(&self.base, Path::new(&format!("part-{n:05}.json")))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartRecord {
    size: u64,
    hash: String,
    etag: String,
}

fn part_len(ticket: &Ticket, n: u32) -> u64 {
    let offset = u64::from(n - 1) * ticket.part_size;
    (ticket.length - offset).min(ticket.part_size)
}

/// Returns whether a new completed object was observed. A subsequent verified
/// read of the exact frozen bytes is mandatory even when this call succeeds.
pub(super) fn create(
    store: &dyn Store,
    key: &str,
    input: &Path,
    root: &Path,
    report: &Capabilities,
) -> Result<bool> {
    let s3 = store.multipart_s3().context("MULTIPART_UNSUPPORTED")?;
    ensure!(report.supported, "MULTIPART_DISABLED");
    let stamp = Stamp::at(input)?;
    let mut file = stamp.open(input)?;
    let (size, hash) = full_hash(&mut file, || Ok(()))?;
    ensure!(size == stamp.size, "SOURCE_CHANGED");
    stamp.check(input, &file)?;
    let (part_size, count) = layout(size)?;
    let ticket = Ticket {
        schema: 1,
        plugin_api: API,
        scope: store.scope()?,
        key: key.to_owned(),
        length: size,
        hash,
        part_size,
    };
    let state = State::open(root, &ticket)?;
    if transfer::exists(store, key)? {
        return Ok(false);
    }
    let upload = state.session(s3, key)?;
    let listed = s3.list_parts(key, &upload).map_err(|e| {
        if e.to_string() == "NOT_FOUND" {
            e.context("MULTIPART_SESSION_UNAVAILABLE")
        } else {
            e
        }
    })?;
    ensure!(
        listed
            .iter()
            .all(|(&n, part)| n <= count && part.size == part_len(&ticket, n)),
        "MULTIPART_PART_MISMATCH"
    );
    let mut expected = BTreeMap::new();
    for n in 1..=count {
        let length = part_len(&ticket, n);
        file.seek(SeekFrom::Start(u64::from(n - 1) * part_size))?;
        let path = state.part_path(n)?;
        let local = load::<PartRecord>(&path, 4096)?;
        if let (Some(part), Some(local)) = (listed.get(&n), local.as_ref()) {
            let (len, hash) = full_hash((&mut file).take(length), || Ok(()))?;
            ensure!(
                len == length
                    && local.size == length
                    && hash == local.hash
                    && local.etag == part.etag,
                "MULTIPART_PART_MISMATCH"
            );
            expected.insert(n, part.clone());
            continue;
        }
        // A server-only part may have been accepted before our response was
        // lost. Re-send the identical slice to this session, never to the key.
        let mut piece = transfer::scratch()?;
        ensure!(
            std::io::copy(&mut (&mut file).take(length), &mut piece)? == length,
            "SHORT_READ"
        );
        stamp.check(input, &file)?;
        piece.rewind()?;
        let (len, hash) = full_hash(&mut piece, || Ok(()))?;
        ensure!(len == length, "SHORT_READ");
        if let Some(local) = local.as_ref() {
            ensure!(
                local.size == length && local.hash == hash,
                "MULTIPART_PART_MISMATCH"
            );
        }
        state.event("part", &json!({"part": n,"size":length,"hash":hash}))?;
        let tag = s3.upload_part(key, &upload, n, piece.path())?;
        if let Some(local) = local {
            ensure!(local.etag == tag, "MULTIPART_PART_MISMATCH");
        } else {
            record(
                &path,
                &PartRecord {
                    size: length,
                    hash,
                    etag: tag.clone(),
                },
            )?;
        }
        expected.insert(
            n,
            Part {
                size: length,
                etag: tag,
            },
        );
    }
    stamp.check(input, &file)?;
    ensure!(
        s3.list_parts(key, &upload)? == expected,
        "MULTIPART_PART_MISMATCH"
    );
    state.event(
        "complete",
        &json!({"parts":expected.len(),"hash":ticket.hash}),
    )?;
    match s3.finish_upload(key, &upload, &expected) {
        Ok(()) => Ok(true),
        Err(e) if e.to_string() == "PRECONDITION_FAILED" => Ok(false),
        Err(e) => Err(e),
    }
}
