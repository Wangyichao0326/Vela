use std::error::Error;
use std::num::NonZeroUsize;

use tokio::sync::Mutex;

use crate::BatchReporter;

use super::*;

#[tokio::test(start_paused = true)]
async fn core_queue_uses_its_own_deadline_and_preserves_remaining_case_budget()
-> Result<(), Box<dyn Error + Send + Sync>> {
    let directory = tempfile::tempdir()?;
    let batch = BatchReporter::start(directory.path(), "admission", NonZeroUsize::MIN)?;
    let reports = batch.case("waiting", &[]);
    let slot = Mutex::new(());
    let busy = slot.lock().await;
    let budget = Duration::from_secs(2);
    let resume = {
        let admission = admit_core(
            &reports,
            Instant::now() + budget,
            Some(Duration::from_secs(10)),
            async { drop(slot.lock().await) },
        );
        tokio::pin!(admission);
        assert!(futures_util::poll!(&mut admission).is_pending());
        tokio::time::advance(Duration::from_secs(4)).await;
        drop(busy);
        admission.await?
    };
    assert_eq!(resume - Instant::now(), budget);

    let _busy = slot.lock().await;
    let waiting = admit_core(
        &reports,
        Instant::now() + budget,
        Some(Duration::from_secs(5)),
        async { drop(slot.lock().await) },
    );
    assert!(matches!(waiting.await, Err(error) if matches!(
        error.downcast_ref::<LifecycleError>(), Some(LifecycleError::Timeout("Core slot admission"))
    )));
    batch.shutdown().await?;
    Ok(())
}
