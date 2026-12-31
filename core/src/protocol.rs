//! Descriptions for host negotiation and stable error codes for adapters.
use serde_json::{Value, json};

pub const SDK_API: u32 = 1;
pub const CATALOG_VERSION: i64 = 2;
pub const COMMAND_SCHEMA: u32 = 1;
pub const VAULT_FORMAT: u32 = 1;

/// The host's exposed formats, independent of Cargo feature unification.
pub enum Formats {
    Catalog,
    Vault,
    CatalogAndVault,
    None,
}

/// Features describe the host entry points. Compiling a module does not
/// authorize a storage instance or an operation.
pub fn describe(host: &str, version: &str, formats: Formats, features: &[&str]) -> Value {
    let mut description = json!({
        "host": host,
        "host_version": version,
        "sdk_api": SDK_API,
        "features": features,
        "delete": false,
        "authoritative_publish": false,
    });
    if matches!(formats, Formats::Catalog | Formats::CatalogAndVault) {
        description["schema"] = json!(CATALOG_VERSION);
        description["catalog"] = json!(CATALOG_VERSION);
        description["command_schema"] = json!(COMMAND_SCHEMA);
    }
    if matches!(formats, Formats::Vault | Formats::CatalogAndVault) {
        description["vault_format"] = json!(VAULT_FORMAT);
    }
    description
}

pub fn error_report(error: &anyhow::Error) -> Value {
    use std::io::ErrorKind;
    let message = error.to_string();
    let code = if is_code(&message) {
        message.as_str()
    } else if let Some(io) = error.downcast_ref::<std::io::Error>() {
        match io.kind() {
            ErrorKind::PermissionDenied => "PERMISSION_REQUIRED",
            ErrorKind::NotFound => "NOT_FOUND",
            ErrorKind::AlreadyExists => "ALREADY_EXISTS",
            ErrorKind::Interrupted => "INTERRUPTED",
            ErrorKind::TimedOut => "RETRY_LATER",
            _ => "IO_ERROR",
        }
    } else if error.downcast_ref::<serde_json::Error>().is_some() {
        "INVALID_JSON"
    } else {
        "OPERATION_FAILED"
    };
    json!({
        "error": message,
        "code": code,
        "retryable": matches!(code, "SPACE_BUSY" | "VAULT_BUSY" | "REPLICA_BUSY" | "SYNC_JOURNAL_BUSY" | "MULTIPART_BUSY" | "ROLE_BUSY" | "RETRY_LATER"),
    })
}

fn is_code(s: &str) -> bool {
    matches!(s, "CANCELLED" | "PAUSED" | "DATALESS" | "QUOTA")
        || (s.len() <= 80
            && s.contains('_')
            && s.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
            && s.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};

    #[test]
    fn errors_classify_without_parsing_platform_details() {
        let busy = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            .context("SPACE_BUSY")
            .unwrap_err();
        assert_eq!(
            error_report(&busy),
            json!({"error":"SPACE_BUSY","code":"SPACE_BUSY","retryable":true})
        );
        for (err, code) in [
            (
                std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                "PERMISSION_REQUIRED",
            ),
            (
                serde_json::from_str::<Value>("{").unwrap_err().into(),
                "INVALID_JSON",
            ),
            (anyhow!("an operation failed"), "OPERATION_FAILED"),
        ] {
            assert_eq!(error_report(&err)["code"], code);
        }
    }
}
