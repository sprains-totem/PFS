# Keep UniFFI / C ABI bridge entry points when native libpfs_sdk_ffi.so is linked.
-keep class dev.pfs.mobile.core.UniFFiNativeSymbols { *; }
-keep class dev.pfs.mobile.core.** { *; }
