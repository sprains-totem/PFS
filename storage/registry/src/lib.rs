//! Static plugin registry, device binding management, capability caching,
//! and failure-domain independence checks (TDD v2.5 §7.4, §10.1, §15.1).

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{now_ms, ErrorCode, PfsError, PfsResult, PLUGIN_API_VERSION};
use pfs_storage_contract::{
    roots_overlap, CapabilityReport, DeviceBinding, PluginDescriptor, StorageProvider,
};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeMap;
use std::sync::Arc;

pub type ProviderFactory = Arc<dyn Fn(&DeviceBinding) -> PfsResult<Arc<dyn StorageProvider>> + Send + Sync>;

struct RegisteredPlugin {
    descriptor: PluginDescriptor,
    factory: ProviderFactory,
}

/// Static compile-time registry (no remote plugin loading per §15.1).
pub struct PluginRegistry {
    plugins: BTreeMap<String, RegisteredPlugin>,
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self {
            plugins: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, descriptor: PluginDescriptor, factory: ProviderFactory) -> PfsResult<()> {
        if descriptor.plugin_api != PLUGIN_API_VERSION {
            return Err(PfsError::new(
                ErrorCode::UnsupportedCommandSchema,
                format!(
                    "plugin '{}' API {} incompatible with host API {}",
                    descriptor.plugin_id, descriptor.plugin_api, PLUGIN_API_VERSION
                ),
                "Upgrade host or plugin to matching plugin_api.",
            ));
        }
        self.plugins.insert(
            descriptor.plugin_id.clone(),
            RegisteredPlugin { descriptor, factory },
        );
        Ok(())
    }

    pub fn list_plugins(&self) -> Vec<PluginDescriptor> {
        self.plugins.values().map(|p| p.descriptor.clone()).collect()
    }

    pub fn resolve(&self, plugin_id: &str, plugin_api: u32) -> PfsResult<PluginDescriptor> {
        let entry = self.plugins.get(plugin_id).ok_or_else(|| {
            PfsError::new(
                ErrorCode::NotFound,
                format!("plugin '{}' is not installed in this host", plugin_id),
                "Keep other instances running; pause tasks targeting this plugin.",
            )
        })?;
        if entry.descriptor.plugin_api != plugin_api {
            return Err(PfsError::new(
                ErrorCode::UnsupportedCommandSchema,
                format!("plugin '{}' API mismatch", plugin_id),
                "Update host bundle.",
            ));
        }
        Ok(entry.descriptor.clone())
    }

    pub fn connect(&self, binding: &DeviceBinding) -> PfsResult<Arc<dyn StorageProvider>> {
        let entry = self.plugins.get(&binding.plugin_id).ok_or_else(|| {
            PfsError::new(
                ErrorCode::NotFound,
                format!("plugin '{}' unavailable", binding.plugin_id),
                "Enable or install matching host build.",
            )
        })?;
        (entry.factory)(binding)
    }
}

/// Register plugin descriptor in SQLite device table.
pub fn persist_plugin(db: &CatalogDb, device_id: &str, desc: &PluginDescriptor, enabled: bool) -> PfsResult<()> {
    let manifest_json = serde_json::to_string(desc).unwrap_or_else(|_| "{}".into());
    db.conn()
        .execute(
            "INSERT INTO storage_plugins (device_id, plugin_id, plugin_version, plugin_api, config_schema, manifest_json, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id, plugin_id) DO UPDATE SET
               plugin_version=?3, plugin_api=?4, config_schema=?5, manifest_json=?6, enabled=?7",
            params![
                device_id,
                desc.plugin_id,
                desc.plugin_version,
                desc.plugin_api as i64,
                desc.config_schema as i64,
                manifest_json,
                enabled as i64,
            ],
        )
        .map_err(map_sql_err)?;
    Ok(())
}

/// Register a storage instance and assign a role while checking root overlap and failure domain independence.
#[allow(clippy::too_many_arguments)]
pub fn register_instance_and_role(
    db: &CatalogDb,
    space_id: &str,
    vault_id: &str,
    instance_id: &str,
    plugin_id: &str,
    root_identity: &str,
    display_name: &str,
    failure_domain: Option<&str>,
    role: &str,
) -> PfsResult<Vec<String>> {
    let mut warnings = Vec::new();
    let tx = db.conn().unchecked_transaction().map_err(map_sql_err)?;
    {
        // Check root overlap within same plugin AND failure_domain independence across ALL plugins.
        let mut stmt = tx
            .prepare_cached(
                "SELECT instance_id, plugin_id, root_identity, failure_domain FROM storage_instances
                 WHERE space_id=?1 AND instance_id!=?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id, instance_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (other_id, other_plugin, other_root, other_fd) = row.map_err(map_sql_err)?;
            if other_plugin == plugin_id && roots_overlap(root_identity, &other_root) {
                warnings.push(format!(
                    "root overlaps with instance '{}': not an independent failure domain",
                    other_id
                ));
                if role == "backup" {
                    return Err(PfsError::new(
                        ErrorCode::InvalidInput,
                        "backup instance root overlaps an existing instance root",
                        "Choose a disjoint root/bucket/account for independent backup.",
                    ));
                }
            }
            if role == "backup" && failure_domain.is_some() && failure_domain == other_fd.as_deref() {
                warnings.push(format!(
                    "backup shares failure_domain with instance '{}': not counted as independent",
                    other_id
                ));
            }
        }
    }

    tx.execute(
        "INSERT INTO storage_instances
         (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active')",
        params![instance_id, space_id, plugin_id, root_identity, display_name, failure_domain],
    )
    .map_err(map_sql_err)?;
    tx.execute(
        "INSERT INTO storage_roles (space_id, vault_id, instance_id, role)
         VALUES (?1, ?2, ?3, ?4)",
        params![space_id, vault_id, instance_id, role],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(warnings)
}

/// Bind device credentials/config reference; increments `config_rev` on credential rotation (§10.1).
pub fn upsert_device_binding(
    db: &CatalogDb,
    device_id: &str,
    instance_id: &str,
    config_ref: &str,
    credential_ref: Option<&str>,
    state: &str,
) -> PfsResult<i64> {
    let tx = db.conn().unchecked_transaction().map_err(map_sql_err)?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT config_rev FROM storage_bindings WHERE device_id=?1 AND instance_id=?2",
            params![device_id, instance_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    let new_rev = existing.map(|r| r + 1).unwrap_or(0);
    tx.execute(
        "INSERT INTO storage_bindings (device_id, instance_id, config_ref, credential_ref, config_rev, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(device_id, instance_id) DO UPDATE SET
           config_ref=?3, credential_ref=?4, config_rev=?5, state=?6",
        params![device_id, instance_id, config_ref, credential_ref, new_rev, state],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(new_rev)
}

/// Cache probed capability report keyed by `(device_id, instance_id, config_rev, plugin_version)`.
pub fn save_capability_report(db: &CatalogDb, report: &CapabilityReport) -> PfsResult<()> {
    let json = serde_json::to_string(report).unwrap_or_else(|_| "{}".into());
    db.conn()
        .execute(
            "INSERT INTO storage_capabilities
             (device_id, instance_id, config_rev, plugin_version, observed_at_ms, expires_at_ms, report_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id, instance_id, config_rev, plugin_version) DO UPDATE SET
               observed_at_ms=?5, expires_at_ms=?6, report_json=?7",
            params![
                report.device_id,
                report.instance_id,
                report.config_rev,
                report.plugin_version,
                report.observed_at_ms,
                report.expires_at_ms,
                json,
            ],
        )
        .map_err(map_sql_err)?;
    Ok(())
}

/// Load effective capability report only if config_rev, plugin_version match,
/// plugin is enabled, binding is ready, and report has not expired (§7.4.3).
pub fn load_valid_capability_report(
    db: &CatalogDb,
    device_id: &str,
    instance_id: &str,
    config_rev: i64,
    plugin_version: &str,
) -> PfsResult<Option<CapabilityReport>> {
    let row: Option<(i64, String, String, Option<i64>)> = db
        .conn()
        .query_row(
            "SELECT c.expires_at_ms, c.report_json, b.state, p.enabled
             FROM storage_capabilities c
             JOIN storage_bindings b ON b.device_id = c.device_id AND b.instance_id = c.instance_id
             JOIN storage_instances i ON i.instance_id = c.instance_id
             LEFT JOIN storage_plugins p ON p.device_id = c.device_id AND p.plugin_id = i.plugin_id
             WHERE c.device_id=?1 AND c.instance_id=?2 AND c.config_rev=?3 AND c.plugin_version=?4",
            params![device_id, instance_id, config_rev, plugin_version],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    let Some((expires_at_ms, json, binding_state, plugin_enabled)) = row else {
        return Ok(None);
    };
    if expires_at_ms <= now_ms() {
        return Ok(None);
    }
    if binding_state != "ready" || plugin_enabled == Some(0) {
        return Ok(None);
    }
    let rep: CapabilityReport = serde_json::from_str(&json).map_err(|e| {
        PfsError::new(ErrorCode::InternalError, e.to_string(), "Re-probe instance.")
    })?;
    Ok(Some(rep))
}
