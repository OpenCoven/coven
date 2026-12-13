use anyhow::Result;
use coven_client::{DaemonClient, DaemonEndpoint};
use std::path::Path;

pub(crate) fn connect(home: &Path) -> Result<DaemonClient> {
    if let Ok(endpoint) = DaemonEndpoint::discover(home) {
        let mut client = DaemonClient::new(endpoint);
        match client.health() {
            Ok(_) => return Ok(client),
            // A crashed daemon can leave a discoverable socket. Only a failed
            // connect proves it is absent. Preserve live peers' protocol and
            // capability errors, and never replay a mutation.
            Err(ref err @ coven_client::ClientError::Io { ref source, .. })
                if err.request_was_definitely_not_sent()
                    && matches!(
                        source.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    crate::daemon::ensure_background_server(
        home,
        &std::env::current_exe()?,
        crate::current_timestamp(),
    )?;
    Ok(DaemonClient::new(DaemonEndpoint::discover(home)?))
}
