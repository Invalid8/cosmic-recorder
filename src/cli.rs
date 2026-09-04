//! Headless mode: record until Ctrl+C.

use anyhow::Result;
use tokio::sync::{mpsc, oneshot};

use crate::recorder::{self, Config};

pub fn run(config: Config) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(async {
        // Negotiating the portal first means the permission dialog — if one
        // appears — is done with before anything starts recording.
        let stream = recorder::open_portal_stream().await?;
        println!("Recording {}x{}", stream.size.0, stream.size.1);

        let (started_tx, started_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let (_control_tx, control_rx) = mpsc::unbounded_channel();

        let recording = tokio::spawn(recorder::record(
            config, stream, started_tx, stop_rx, control_rx,
        ));

        match started_rx.await {
            Ok(output) => {
                println!("→ {}", output.display());
                println!("Press Ctrl+C to stop.");
            }
            // The recorder dropped the sender: it failed before producing
            // frames. Surface that error instead of waiting for Ctrl+C.
            Err(_) => {
                return Err(recording
                    .await?
                    .expect_err("no started signal yet Ok result"));
            }
        }

        tokio::signal::ctrl_c().await?;
        println!("\nStopping — finalizing file…");
        let _ = stop_tx.send(());

        let output = recording.await??;
        println!("Saved {}", output.display());
        Ok(())
    })
}
