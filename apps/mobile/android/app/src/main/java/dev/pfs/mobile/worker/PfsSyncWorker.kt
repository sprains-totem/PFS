package dev.pfs.mobile.worker

import android.content.Context
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import dev.pfs.mobile.PfsApplication

/**
 * Wake-only WorkManager worker (TDD v2.5 §11.2, M01/M03).
 *
 * Design invariant:
 * - Holds ZERO business queue, ZERO Room task table, ZERO SharedPreferences pending list.
 * - Simply wakes [PfsWorkRunner], which claims durable jobs exclusively from Core's `jobs` queue.
 * - Duplicate wakeups are harmless because Core enforces `(kind, dedup_key, input_rev)` idempotency
 *   and `op_id = import_id` receipt reconciliation.
 */
class PfsSyncWorker(
    appContext: Context,
    params: WorkerParameters,
) : CoroutineWorker(appContext, params) {

    override suspend fun doWork(): Result {
        val app = applicationContext as? PfsApplication
            ?: return Result.failure()

        val runner = app.workRunner
        return when (runner.runOnce(workerTag = "workmanager-${id.toString().take(8)}")) {
            is PfsWorkRunner.RunOutcome.Idle,
            is PfsWorkRunner.RunOutcome.Progressed,
            is PfsWorkRunner.RunOutcome.Paused,
            is PfsWorkRunner.RunOutcome.NeedsReview,
            -> Result.success()

            is PfsWorkRunner.RunOutcome.RetryableFailure -> Result.retry()
        }
    }
}

/**
 * Helper to enqueue a pure wakeup doorbell with OS network/charging constraints.
 * Uses [ExistingWorkPolicy.KEEP] so repeated triggers never fan out duplicate workers.
 */
object PfsWorkScheduler {
    const val UNIQUE_WAKE_WORK_NAME = "pfs-core-durable-queue-wake"

    fun enqueueWake(
        context: Context,
        requireUnmeteredWifi: Boolean = true,
        requireCharging: Boolean = false,
    ) {
        val constraints = Constraints.Builder()
            .setRequiredNetworkType(if (requireUnmeteredWifi) NetworkType.UNMETERED else NetworkType.CONNECTED)
            .setRequiresCharging(requireCharging)
            .build()

        val request = OneTimeWorkRequestBuilder<PfsSyncWorker>()
            .setConstraints(constraints)
            .build()

        WorkManager.getInstance(context)
            .enqueueUniqueWork(UNIQUE_WAKE_WORK_NAME, ExistingWorkPolicy.KEEP, request)
    }
}
