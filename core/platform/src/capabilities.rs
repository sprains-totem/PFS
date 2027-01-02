//! Dynamic 12-flag node capabilities matching `platforms/capability-matrix.json` (TDD v2.5 §11.5).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfflineBehavior {
    IndexOnly,
    CachedRead,
    LocalRw,
    OfflineQueuedSync,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCapabilityContext {
    pub is_managed: bool,
    pub is_readonly_view: bool,
    pub source_online: bool,
    pub is_granted: bool,
    pub is_mobile: bool,
    pub has_local_cache: bool,
    pub is_unique_unsynced: bool,
    pub is_pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCapabilities {
    pub browse: bool,
    pub hydrate: bool,
    pub stream: bool,
    pub create: bool,
    pub rename: bool,
    pub move_entry: bool,
    pub add_to_collection: bool,
    pub remove_from_collection: bool,
    pub edit_metadata: bool,
    pub delete_to_trash: bool,
    pub restore: bool,
    pub evict: bool,
    pub requires_app_confirmation: bool,
    pub offline_behavior: OfflineBehavior,
}

/// Compute honest UI/adapter capabilities for a node per TDD v2.5 §11.5.
pub fn compute_node_capabilities(ctx: &NodeCapabilityContext) -> NodeCapabilities {
    let readable = ctx.is_granted && (ctx.source_online || ctx.has_local_cache || ctx.is_managed);
    let writable_tree = ctx.is_granted && !ctx.is_readonly_view && !ctx.is_mobile;
    let can_evict = ctx.has_local_cache && !ctx.is_unique_unsynced && !ctx.is_pinned;

    let offline_behavior = if !ctx.is_granted {
        OfflineBehavior::Unavailable
    } else if ctx.source_online {
        if ctx.is_mobile {
            OfflineBehavior::OfflineQueuedSync
        } else {
            OfflineBehavior::LocalRw
        }
    } else if ctx.has_local_cache {
        OfflineBehavior::CachedRead
    } else if ctx.is_managed {
        OfflineBehavior::IndexOnly
    } else {
        OfflineBehavior::Unavailable
    };

    NodeCapabilities {
        browse: readable,
        hydrate: ctx.is_managed && ctx.is_granted && ctx.source_online,
        stream: ctx.is_granted && ctx.source_online,
        create: writable_tree && ctx.source_online,
        rename: writable_tree && (ctx.source_online || ctx.is_managed),
        move_entry: writable_tree && (ctx.source_online || ctx.is_managed),
        add_to_collection: ctx.is_granted && !ctx.is_readonly_view,
        remove_from_collection: ctx.is_granted && !ctx.is_readonly_view,
        edit_metadata: ctx.is_granted && !ctx.is_readonly_view,
        delete_to_trash: writable_tree && !ctx.is_unique_unsynced && ctx.source_online,
        restore: ctx.is_managed && ctx.is_granted && !ctx.is_readonly_view,
        evict: can_evict,
        requires_app_confirmation: true,
        offline_behavior,
    }
}
