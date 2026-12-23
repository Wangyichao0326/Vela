//! Compile and dispatch approved files and edit plans.

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod access;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod blocking;
mod compile;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod edit;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod files;
mod limits;
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
mod line_endings;
mod pattern;
mod ranges;

pub(crate) use compile::compile_filesystem;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) use handler::PlanHandler;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod handler {
    use std::sync::Arc;

    use vela_protocol::JsonValue;
    use vela_protocol::contracts::filesystem::{FilesystemLease, FilesystemPage};

    use super::{edit, files};
    use crate::registry::{ModeAToolContext, ModeAToolFuture, ModeAToolHandler};

    pub(crate) struct PlanHandler {
        pub lease: Arc<FilesystemLease>,
        pub page: Arc<FilesystemPage>,
        pub _slot: tokio::sync::OwnedSemaphorePermit,
    }

    impl ModeAToolHandler for PlanHandler {
        fn invoke(&self, _: JsonValue, ctx: ModeAToolContext) -> ModeAToolFuture {
            let lease = self.lease.clone();
            let page = self.page.clone();
            Box::pin(async move {
                if lease.plan.is_edit() {
                    edit::execute(&ctx, lease, page).await
                } else {
                    files::execute(&ctx, lease, page).await
                }
            })
        }
    }
}
