use super::*;
use std::process::{Command, Stdio};
use url::Url;

pub struct Remote {
    binding: Binding,
    base: Url,
    credentials: Option<String>,
}
pub(super) struct Response {
    pub(super) status: u16,
    headers: String,
}
impl Response {
    pub(super) fn header(&self, k: &str) -> Option<&str> {
        self.headers
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find_map(|(key, v)| key.eq_ignore_ascii_case(k).then_some(v.trim()))
    }
    fn unique(&self, k: &str) -> Result<Option<&str>> {
        let mut values = self
            .headers
            .lines()
            .filter_map(|l| l.split_once(':'))
            .filter_map(|(name, value)| name.eq_ignore_ascii_case(k).then_some(value.trim()));
        let value = values.next();
        ensure!(values.next().is_none(), "INVALID_RESPONSE");
        Ok(value)
    }
}
fn strong_etag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value.as_bytes()[1..value.len() - 1]
            .iter()
            .all(|&b| b == 0x21 || (0x23..=0x7e).contains(&b))
}
impl Remote {
    pub fn open(binding: &Binding, credentials: Option<&str>) -> Result<Self> {
        let mut base = Url::parse(&binding.root)?;
        ensure!(
            base.scheme() == "https"
                || (base.scheme() == "http"
                    && matches!(base.host_str(), Some("127.0.0.1" | "[::1]"))),
            "HTTPS_REQUIRED"
        );
        ensure!(
            base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "UNSAFE_ENDPOINT"
        );
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        if !binding.prefix.is_empty() {
            validate(&binding.prefix)?;
        }
        if binding.plugin == "s3" {
            ensure!(
                !binding.region.is_empty()
                    && binding
                        .region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "INVALID_REGION"
            );
        }
        if let Some(c) = credentials {
            ensure!(
                c.contains(':') && !c.contains(['\r', '\n', '\0']),
                "INVALID_CREDENTIAL"
            );
        }
        Ok(Self {
            binding: binding.clone(),
            base,
            credentials: credentials.map(str::to_owned),
        })
    }
    fn target(&self, key: &str) -> Result<Url> {
        validate(key.trim_end_matches('/'))?;
        Ok(self.base.join(&self.prefixed(key))?)
    }
    pub(super) fn prefixed(&self, key: &str) -> String {
        if self.binding.prefix.is_empty() {
            key.into()
        } else {
            format!("{}/{key}", self.binding.prefix)
        }
    }

    pub(super) fn query_url(&self, key: &str, pairs: &[(&str, &str)]) -> Result<Url> {
        let mut url = self.target(key)?;
        {
            let mut query = url.query_pairs_mut();
            for (name, value) in pairs {
                query.append_pair(name, value);
            }
        }
        Ok(url)
    }

    pub(super) fn call(
        &self,
        url: &Url,
        method: &str,
        headers: &[String],
        input: Option<&Path>,
        output: &File,
        max_body: u64,
    ) -> Result<Response> {
        let file = tempfile::NamedTempFile::new()?;
        let mut cmd = Command::new(curl_binary()?);
        cmd.args([
            "-q",
            "--silent",
            "--globoff",
            "--connect-timeout",
            "8",
            "--max-time",
            "120",
            "--max-redirs",
            "0",
            "--max-filesize",
        ])
        .arg(max_body.clamp(1, i64::MAX as u64).to_string())
        .args(["--config", "-", "--dump-header"])
        .arg(file.path())
        .args(["--request", method, "--url", url.as_str()]);
        if url.scheme() == "http" {
            cmd.args(["--noproxy", "*"]);
        }
        if method == "HEAD" {
            cmd.arg("--head");
        }
        if let Some(path) = input {
            cmd.arg("--upload-file").arg(path);
        }
        for h in headers {
            cmd.arg("--header").arg(h);
        }
        if self.binding.plugin == "s3" && self.credentials.is_some() {
            cmd.arg("--aws-sigv4")
                .arg(format!("aws:amz:{}:s3", self.binding.region));
        }
        cmd.env_remove("PFS_STORAGE_AUTH")
            .env_remove("PFS_STORAGE_DEST_AUTH")
            .stdin(Stdio::piped())
            .stdout(if method == "HEAD" {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let body = (|| -> Result<bool> {
            if let Some(c) = &self.credentials {
                let escaped = c.replace('\\', "\\\\").replace('"', "\\\"");
                writeln!(
                    child.stdin.as_mut().context("AUTH_UNAVAILABLE")?,
                    "user = \"{escaped}\""
                )?;
            }
            drop(child.stdin.take());
            if let Some(mut stdout) = child.stdout.take() {
                // curl versions before 8.4 can exceed max-filesize on chunked
                // responses. Count independently and never spill beyond the cap.
                let written = std::io::copy(&mut (&mut stdout).take(max_body), &mut &*output)?;
                if written == max_body {
                    let mut extra = [0];
                    return Ok(stdout.read(&mut extra)? != 0);
                }
            }
            Ok(false)
        })();
        if !matches!(body, Ok(false)) {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let writes = matches!(method, "PUT" | "POST" | "DELETE");
        let too_large = body? || status.code() == Some(63);
        ensure!(
            status.success() || too_large,
            if writes {
                "WRITE_UNKNOWN"
            } else {
                "RETRY_LATER"
            }
        );
        let all_headers = fs::read_to_string(file.path())?;
        let headers = all_headers
            .rsplit("\r\n\r\n")
            .find(|part| part.starts_with("HTTP/"))
            .context("INVALID_RESPONSE")?;
        let status = headers
            .lines()
            .rev()
            .find(|l| l.starts_with("HTTP/"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .context("INVALID_RESPONSE")?;
        match status {
            206 if too_large => bail!("INVALID_RANGE_RESPONSE"),
            200..=299 if too_large => bail!("BODY_TOO_LARGE"),
            200..=299 => Ok(Response {
                status,
                headers: headers.to_owned(),
            }),
            401 | 403 => bail!("PERMISSION_REQUIRED"),
            404 => bail!("NOT_FOUND"),
            412 => bail!("PRECONDITION_FAILED"),
            416 => bail!("INVALID_RANGE_RESPONSE"),
            409 if writes => bail!("WRITE_UNKNOWN"),
            429 => bail!("RATE_LIMITED"),
            507 => bail!("QUOTA"),
            _ if writes => bail!("WRITE_UNKNOWN"),
            _ => bail!("RETRY_LATER"),
        }
    }
    fn list_s3(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<Page> {
        let mut url = self.base.clone();
        let token_in = parse_cursor(&self.binding, prefix, cursor)?;
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("list-type", "2")
            .append_pair("prefix", &self.prefixed(prefix))
            .append_pair("max-keys", &limit.to_string());
        if let Some(t) = token_in {
            pairs.append_pair("continuation-token", &t);
        }
        drop(pairs);
        let mut file = tempfile::tempfile()?;
        ensure!(
            self.call(&url, "GET", &[], None, &file, 8 * 1024 * 1024)?
                .status
                == 200,
            "INVALID_LIST"
        );
        file.rewind()?;
        let mut text = String::new();
        file.take(8 * 1024 * 1024).read_to_string(&mut text)?;
        let doc = roxmltree::Document::parse(&text)?;
        let root = doc.root_element();
        ensure!(root.tag_name().name() == "ListBucketResult", "INVALID_LIST");
        let val = |name: &str| {
            root.children()
                .find(|c| c.tag_name().name() == name)
                .and_then(|c| c.text())
        };
        let truncated = val("IsTruncated")
            .context("INVALID_LIST")?
            .parse::<bool>()?;
        let next = if truncated {
            let next = val("NextContinuationToken").context("INCOMPLETE_LIST")?;
            ensure!(!next.is_empty(), "INCOMPLETE_LIST");
            Some(token(&self.binding, prefix, next)?)
        } else {
            None
        };
        let mut items = vec![];
        for node in root
            .children()
            .filter(|c| c.tag_name().name() == "Contents")
        {
            let k = node
                .children()
                .find(|c| c.tag_name().name() == "Key")
                .and_then(|c| c.text())
                .context("INVALID_LIST")?;
            let key = k.strip_prefix(&self.prefixed("")).context("OUT_OF_SCOPE")?;
            if key == prefix {
                continue;
            }
            validate(key)?;
            ensure!(key.starts_with(prefix), "OUT_OF_SCOPE");
            items.push(key.to_owned());
        }
        ensure!(
            items.len() <= limit && (!truncated || !items.is_empty()),
            "INCOMPLETE_LIST"
        );
        Ok(Page {
            items,
            cursor: next,
        })
    }
    fn list_dav(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<Page> {
        let url = self.target(prefix)?;
        let mut file = tempfile::tempfile()?;
        let resp = self.call(
            &url,
            "PROPFIND",
            &["Depth: 1".into()],
            None,
            &file,
            16 * 1024 * 1024,
        )?;
        ensure!(resp.status == 207, "INVALID_LIST");
        file.rewind()?;
        let mut text = String::new();
        file.take(16 * 1024 * 1024).read_to_string(&mut text)?;
        let doc = roxmltree::Document::parse(&text)?;
        let root = doc.root_element();
        ensure!(root.tag_name().name() == "multistatus", "INVALID_LIST");
        let mut items = vec![];
        let mut saw_root = false;
        for node in root
            .children()
            .filter(|n| n.tag_name().name() == "response")
        {
            let href = node
                .children()
                .find(|n| n.tag_name().name() == "href")
                .and_then(|n| n.text())
                .context("INVALID_LIST")?;
            let resolved = url.join(href)?;
            ensure!(
                resolved.origin() == url.origin() && resolved.query().is_none(),
                "OUT_OF_SCOPE"
            );
            let mut statuses = node
                .descendants()
                .filter(|n| n.tag_name().name() == "status")
                .peekable();
            ensure!(
                statuses.peek().is_some()
                    && statuses.all(|n| n
                        .text()
                        .is_some_and(|s| s.split_whitespace().nth(1) == Some("200"))),
                "INCOMPLETE_LIST"
            );
            if resolved.path().trim_end_matches('/') == url.path().trim_end_matches('/') {
                ensure!(!saw_root, "INCOMPLETE_LIST");
                saw_root = true;
                continue;
            }
            let name = resolved
                .path()
                .strip_prefix(url.path())
                .context("OUT_OF_SCOPE")?;
            ensure!(!name.ends_with('/'), "UNSUPPORTED_STORAGE_ENTRY");
            validate(name)?;
            ensure!(!name.contains('/'), "OUT_OF_SCOPE");
            items.push(format!("{prefix}{name}"));
        }
        ensure!(saw_root, "INCOMPLETE_LIST");
        page(&self.binding, prefix, cursor, limit, items)
    }
}
impl Store for Remote {
    fn binding(&self) -> &Binding {
        &self.binding
    }
    fn multipart_s3(&self) -> Option<&Remote> {
        (self.binding.plugin == "s3").then_some(self)
    }
    fn location(&self) -> Location {
        let root = if self.binding.prefix.is_empty() {
            self.base.clone()
        } else {
            self.base
                .join(&format!("{}/", self.binding.prefix))
                .expect("validated prefix")
        };
        Location::Remote(root)
    }
    fn stat(&self, key: &str) -> Result<Stat> {
        let resp = self.call(
            &self.target(key)?,
            "HEAD",
            &[],
            None,
            &tempfile::tempfile()?,
            u64::MAX,
        )?;
        ensure!(resp.status == 200, "INVALID_STAT");
        Ok(Stat {
            size: resp
                .unique("content-length")?
                .context("UNKNOWN_LENGTH")?
                .parse()?,
            etag: resp
                .unique("etag")?
                .filter(|v| strong_etag(v))
                .map(str::to_string),
            stamp: None,
        })
    }
    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<Page> {
        ensure!(
            (1..=1000).contains(&limit) && prefix.ends_with('/'),
            "INVALID_PAGE"
        );
        validate(prefix.trim_end_matches('/'))?;
        if self.binding.plugin == "s3" {
            self.list_s3(prefix, cursor, limit)
        } else {
            self.list_dav(prefix, cursor, limit)
        }
    }
    fn read_pinned(
        &self,
        key: &str,
        sink: &mut File,
        stat: &Stat,
        range: Option<(u64, u64)>,
    ) -> Result<()> {
        let size = stat.size;
        let mut scratch = tempfile::tempfile()?;
        let mut headers = vec!["Cache-Control: no-cache".into()];
        if let Some(tag) = &stat.etag {
            headers.push(format!("If-Match: {tag}"));
        }
        if let Some((off, len)) = range {
            ensure!(stat.etag.is_some(), "RANGE_VERSION_UNAVAILABLE");
            ensure!(off <= size && len <= size - off, "INVALID_RANGE");
            if len == 0 {
                return Ok(());
            }
            headers.push(format!("Range: bytes={off}-{}", off + len - 1));
        }
        let response = self
            .call(
                &self.target(key)?,
                "GET",
                &headers,
                None,
                &scratch,
                range.map_or(size, |(_, len)| len),
            )
            .map_err(|e| {
                if range.is_some() && e.to_string() == "BODY_TOO_LARGE" {
                    anyhow::anyhow!("RANGE_UNSUPPORTED")
                } else {
                    e
                }
            })?;
        if let Some(tag) = &stat.etag {
            ensure!(
                response.unique("etag")? == Some(tag.as_str()),
                "VERSION_CHANGED"
            );
        }
        ensure!(
            response
                .unique("content-encoding")?
                .is_none_or(|v| v.eq_ignore_ascii_case("identity")),
            "INVALID_RESPONSE"
        );
        if let Some((off, len)) = range {
            ensure!(response.status != 200, "RANGE_UNSUPPORTED");
            let expected = format!("bytes {off}-{}/{size}", off + len - 1);
            ensure!(
                response.status == 206
                    && response.unique("content-range")? == Some(expected.as_str())
                    && scratch.metadata()?.len() == len,
                "INVALID_RANGE_RESPONSE"
            );
        } else {
            ensure!(
                response.status == 200
                    && response.unique("content-range")?.is_none()
                    && scratch.metadata()?.len() == size,
                "SHORT_READ"
            );
        }
        scratch.rewind()?;
        std::io::copy(&mut scratch, sink)?;
        Ok(())
    }
    fn create(&self, key: &str, input: &Path) -> Result<()> {
        let headers = [
            "If-None-Match: *".into(),
            "Content-Type: application/octet-stream".into(),
        ];
        let response = self.call(
            &self.target(key)?,
            "PUT",
            &headers,
            Some(input),
            &tempfile::tempfile()?,
            1024 * 1024,
        )?;
        ensure!(matches!(response.status, 200 | 201 | 204), "WRITE_UNKNOWN");
        Ok(())
    }
}

fn curl_binary() -> Result<std::path::PathBuf> {
    #[cfg(unix)]
    return Ok(std::path::PathBuf::from("/usr/bin/curl"));
    #[cfg(windows)]
    {
        // Prefer the operating system binary to an executable found on PATH.
        let root = std::env::var_os("SystemRoot").context("CURL_UNAVAILABLE")?;
        let path = std::path::PathBuf::from(root)
            .join("System32")
            .join("curl.exe");
        ensure!(path.is_absolute() && path.is_file(), "CURL_UNAVAILABLE");
        Ok(path)
    }
}
