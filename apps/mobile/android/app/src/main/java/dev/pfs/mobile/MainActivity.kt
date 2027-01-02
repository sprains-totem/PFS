package dev.pfs.mobile

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.pfs.mobile.ui.PfsMobileApp
import dev.pfs.mobile.ui.PfsViewModel
import dev.pfs.mobile.ui.PfsViewModelFactory
import dev.pfs.mobile.ui.theme.PfsTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val app = application as PfsApplication
        setContent {
            PfsTheme {
                val vm: PfsViewModel = viewModel(
                    factory = PfsViewModelFactory(app)
                )
                PfsMobileApp(viewModel = vm)
            }
        }
    }
}
