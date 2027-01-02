// Experimental macOS NSFileProviderReplicatedExtension adapter (TDD v2.5 §11.2, Phase 0/P4).
//
// Design invariants:
// - Routes all domain logic through the shared C ABI (`pfs_sdk.h`); zero duplicated rules in Swift.
// - rootContainer metadata path stays keyless (does not require decrypting Vault secrets).
// - Ambiguous Finder callbacks (rename/move that cannot distinguish Entry vs Asset) are explicitly
//   rejected and redirected to the desktop app (§11.2).

import Foundation
#if canImport(FileProvider)
import FileProvider

public enum PfsFileProviderError: Error, CustomStringConvertible {
    case sdkNotOpen
    case ambiguousEntryVsAsset(String)
    case coreError(String)

    public var description: String {
        switch self {
        case .sdkNotOpen:
            return "PFS SDK handle is not open; unlock workspace in the desktop app."
        case .ambiguousEntryVsAsset(let op):
            return "Ambiguous Finder operation '\(op)': cannot distinguish Entry vs Asset. Please perform this action inside the PFS app."
        case .coreError(let msg):
            return msg
        }
    }
}

/// Thin Swift wrapper over the C ABI exported by `pfs-sdk`.
public final class PfsCoreClient {
    private var handle: OpaquePointer?

    public init() {}

    public func invoke(method: String, requestJSON: String) throws -> String {
        guard let h = handle else {
            throw PfsFileProviderError.sdkNotOpen
        }
        guard let cResp = pfs_ffi_invoke(h, method, requestJSON) else {
            throw PfsFileProviderError.coreError("NULL response from pfs_ffi_invoke(\(method))")
        }
        defer { pfs_ffi_free_string(cResp) }
        return String(cString: cResp)
    }

    public func close() {
        if let h = handle {
            pfs_sdk_close(h)
            handle = nil
        }
    }

    deinit {
        close()
    }
}

/// Replicated File Provider extension enforcing TDD v2.5 safety gates.
public final class PfsFileProviderExtension: NSObject, NSFileProviderReplicatedExtension {
    private let domain: NSFileProviderDomain
    private let core = PfsCoreClient()

    public required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
    }

    public func invalidate() {
        core.close()
    }

    public func item(
        for identifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void
    ) -> Progress {
        // Keyless rootContainer path (§11.2).
        if identifier == .rootContainer {
            completionHandler(PfsRootContainerItem(domainIdentifier: domain.identifier.rawValue), nil)
            return Progress()
        }
        completionHandler(nil, NSFileProviderError(.noSuchItem))
        return Progress()
    }

    public func fetchContents(
        for itemIdentifier: NSFileProviderItemIdentifier,
        version requestedVersion: NSFileProviderItemVersion?,
        request: NSFileProviderRequest,
        completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void
    ) -> Progress {
        completionHandler(nil, nil, PfsFileProviderError.sdkNotOpen)
        return Progress()
    }

    public func createItem(
        basedOn itemTemplate: NSFileProviderItem,
        fields: NSFileProviderItemFields,
        contents url: URL?,
        options: NSFileProviderCreateItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void
    ) -> Progress {
        completionHandler(nil, [], false, PfsFileProviderError.ambiguousEntryVsAsset("create"))
        return Progress()
    }

    public func modifyItem(
        _ item: NSFileProviderItem,
        baseVersion version: NSFileProviderItemVersion,
        changedFields: NSFileProviderItemFields,
        contents newContents: URL?,
        options: NSFileProviderModifyItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void
    ) -> Progress {
        if changedFields.contains(.filename) || changedFields.contains(.parentItemIdentifier) {
            completionHandler(nil, [], false, PfsFileProviderError.ambiguousEntryVsAsset("rename_or_move"))
            return Progress()
        }
        completionHandler(nil, [], false, PfsFileProviderError.sdkNotOpen)
        return Progress()
    }

    public func deleteItem(
        identifier: NSFileProviderItemIdentifier,
        baseVersion version: NSFileProviderItemVersion,
        options: NSFileProviderDeleteItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping (Error?) -> Void
    ) -> Progress {
        completionHandler(PfsFileProviderError.ambiguousEntryVsAsset("delete"))
        return Progress()
    }

    public func enumerator(
        for containerItemIdentifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest
    ) throws -> NSFileProviderEnumerator {
        return PfsFileProviderEnumerator(containerID: containerItemIdentifier)
    }
}

private final class PfsRootContainerItem: NSObject, NSFileProviderItem {
    let domainIdentifier: String
    init(domainIdentifier: String) { self.domainIdentifier = domainIdentifier }

    var itemIdentifier: NSFileProviderItemIdentifier { .rootContainer }
    var parentItemIdentifier: NSFileProviderItemIdentifier { .rootContainer }
    var filename: String { "Personal Data Space" }
    var contentType: UTType { .folder }
    var capabilities: NSFileProviderItemCapabilities { [.allowsReading, .allowsContentEnumerating] }
}

private final class PfsFileProviderEnumerator: NSObject, NSFileProviderEnumerator {
    let containerID: NSFileProviderItemIdentifier
    init(containerID: NSFileProviderItemIdentifier) { self.containerID = containerID }

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        observer.finishEnumerating(upTo: nil)
    }
}
#endif
