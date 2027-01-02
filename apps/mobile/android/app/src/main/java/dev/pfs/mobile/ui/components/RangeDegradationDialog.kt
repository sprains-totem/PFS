package dev.pfs.mobile.ui.components

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.storage.DirectReadState
import dev.pfs.mobile.storage.NetworkKind
import java.util.Locale

/**
 * Consent dialog displayed when a storage instance does not support verified Range slicing
 * (e.g., WebDAV proxy returning HTTP 200 full body) and M02 requires explicit user approval
 * before downloading the complete object.
 */
@Composable
fun RangeDegradationDialog(
    prompt: DirectReadState.NeedsFullDownloadConsent,
    onAllowOnce: () -> Unit,
    onDeny: () -> Unit,
) {
    val sizeText = formatBytes(prompt.objectSizeBytes)
    val networkText = when (prompt.networkKind) {
        NetworkKind.WIFI_UNMETERED -> "Wi-Fi（非计费）"
        NetworkKind.CELLULAR_METERED -> "移动数据（计费网络）"
        NetworkKind.OFFLINE -> "离线"
    }

    AlertDialog(
        onDismissRequest = onDeny,
        title = { Text("需要确认整件下载（Range 降级）") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(prompt.displayName, style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                Text(prompt.reason, style = MaterialTheme.typography.bodyMedium)
                Text("存储实例：${prompt.instanceId} (${prompt.pluginId})", style = MaterialTheme.typography.bodySmall)
                Text("对象大小：$sizeText", style = MaterialTheme.typography.bodySmall)
                Text("当前网络：$networkText", style = MaterialTheme.typography.bodySmall)
                if (prompt.blockedByCellularPolicy) {
                    Text(
                        "提示：当前策略禁止在移动网络下自动整件下载。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                if (prompt.blockedByCacheLimit) {
                    Text(
                        "提示：对象超过单次整件下载上限或可用缓存空间。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
            }
        },
        confirmButton = {
            Button(
                onClick = onAllowOnce,
                enabled = !prompt.blockedByCacheLimit,
            ) {
                Text("仅允许本次下载 ($sizeText)")
            }
        },
        dismissButton = {
            OutlinedButton(onClick = onDeny) {
                Text("暂不下载")
            }
        },
    )
}

fun formatBytes(bytes: Long): String {
    if (bytes < 1024L) return "$bytes B"
    val kb = bytes / 1024.0
    if (kb < 1024.0) return String.format(Locale.US, "%.1f KiB", kb)
    val mb = kb / 1024.0
    if (mb < 1024.0) return String.format(Locale.US, "%.1f MiB", mb)
    return String.format(Locale.US, "%.2f GiB", mb / 1024.0)
}
