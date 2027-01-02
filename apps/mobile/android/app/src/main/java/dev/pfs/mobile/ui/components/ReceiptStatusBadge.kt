package dev.pfs.mobile.ui.components

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.core.OperationReceiptRecord

@Composable
fun ReceiptStatusChip(
    status: MobileDisplayStatus,
    modifier: Modifier = Modifier,
) {
    val (bg, fg, stroke) = when (status) {
        MobileDisplayStatus.LOCAL_ONLY -> Triple(
            Color(0xFFF1F5F9), Color(0xFF334155), Color(0xFFCBD5E1)
        )
        MobileDisplayStatus.PENDING_UPLOAD -> Triple(
            Color(0xFFFEF3C7), Color(0xFF92400E), Color(0xFFFCD34D)
        )
        MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH -> Triple(
            Color(0xFFE0F2FE), Color(0xFF075985), Color(0xFF7DD3FC)
        )
        MobileDisplayStatus.SYNCED_COMMITTED -> Triple(
            Color(0xFFDCFCE7), Color(0xFF166534), Color(0xFF86EFAC)
        )
        MobileDisplayStatus.CONFLICT -> Triple(
            Color(0xFFFEE2E2), Color(0xFF991B1B), Color(0xFFFCA5A5)
        )
        MobileDisplayStatus.REJECTED -> Triple(
            Color(0xFFFCE7F3), Color(0xFF9D174D), Color(0xFFF9A8D4)
        )
        MobileDisplayStatus.BACKUP_COVERED -> Triple(
            Color(0xFFCCFBF1), Color(0xFF115E59), Color(0xFF5EEAD4)
        )
    }

    Text(
        text = status.labelZh,
        style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
        color = fg,
        modifier = modifier
            .background(bg, RoundedCornerShape(999.dp))
            .border(1.dp, stroke, RoundedCornerShape(999.dp))
            .padding(horizontal = 8.dp, vertical = 3.dp),
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ReceiptStatusRow(
    record: OperationReceiptRecord?,
    modifier: Modifier = Modifier,
) {
    FlowRow(
        modifier = modifier,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        ReceiptStatusMapper.statusBadges(record).forEach { badge ->
            ReceiptStatusChip(status = badge)
        }
    }
}
