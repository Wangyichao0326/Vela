use std::net::SocketAddr;
use std::num::NonZeroUsize;

use tokio::net::TcpListener;

use crate::harness::case::prepare;
use crate::{BatchReporter, TestCase, TestSuite};

use super::*;

#[tokio::test]
async fn overlapping_preparation_binds_distinct_ports_and_releases_them() -> Result<(), BoxError> {
    let directory = tempfile::tempdir()?;
    let work = directory.path().join("work");
    std::fs::create_dir(&work)?;
    let batch = BatchReporter::start(directory.path(), "ports", NonZeroUsize::MIN)?;
    let suite = TestSuite::new("ports").case(
        TestCase::new("port", "mock port")
            .no_model_requests()
            .scenario(noop),
    );
    let settings = prepare(&suite, "port")?.config.table;
    let (mut first, mut second) = (Resources::default(), Resources::default());
    let (first_report, second_report) = (batch.case("first", &[]), batch.case("second", &[]));
    tokio::try_join!(
        first.prepare(
            Some(work.clone()),
            settings.clone(),
            Vec::new(),
            &first_report
        ),
        second.prepare(Some(work.clone()), settings, Vec::new(), &second_report),
    )?;
    let first_addr = mock_addr(&first)?;
    let second_addr = mock_addr(&second)?;
    assert_ne!(first_addr, second_addr);
    assert_ne!(first.workspace()?, second.workspace()?);

    let mut first_cleanup = Teardown::default();
    let mut second_cleanup = Teardown::default();
    tokio::join!(
        first.teardown(&mut first_cleanup),
        second.teardown(&mut second_cleanup)
    );
    assert!(first_cleanup.errors.is_empty() && second_cleanup.errors.is_empty());
    assert!(std::fs::read_dir(&work)?.next().transpose()?.is_none());
    let _listeners = tokio::try_join!(
        TcpListener::bind(first_addr),
        TcpListener::bind(second_addr)
    )?;
    batch.shutdown().await?;
    Ok(())
}

fn mock_addr(resources: &Resources) -> Result<SocketAddr, BoxError> {
    let url = resources.mock()?.base_url();
    let addr = url
        .strip_prefix("http://")
        .and_then(|path| path.strip_suffix("/v1"))
        .ok_or_else(|| std::io::Error::other("unexpected model mock URL"))?;
    Ok(addr.parse()?)
}

fn noop<'a>(_: &'a mut crate::ScenarioContext<'_>) -> crate::ScenarioFuture<'a> {
    Box::pin(async { Ok(()) })
}
