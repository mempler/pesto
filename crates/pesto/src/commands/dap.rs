use std::io::BufReader;
use std::io::{self};
use std::net::TcpListener;

use clap::Args;
use log::info;

use crate::dap;

#[derive(Args, Default)]
pub(crate) struct DapCommand {
    /// Path to the Bazel binary.
    #[clap(long = "bazel_path")]
    pub(crate) bazel_path: Option<String>,

    /// Optional TCP port to listen on instead of using stdin/stdout.
    #[clap(long = "port")]
    pub(crate) port: Option<u16>,
}

impl DapCommand {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        let bazel_path = self.bazel_path.unwrap_or_else(|| "bazel".to_string());
        if let Some(port) = self.port {
            let listener = TcpListener::bind(("127.0.0.1", port))?;
            info!("pesto DAP listening on 127.0.0.1:{port}");
            let (stream, peer) = listener.accept()?;
            info!("pesto DAP client connected from {peer}");
            let reader = BufReader::new(stream.try_clone()?);
            dap::session::run(reader, stream, bazel_path)
        } else {
            // `dap::session::run` requires `Send`, and `io::StdinLock` is `!Send`.
            #[allow(clippy::bufreader_stdin)]
            let reader = BufReader::new(io::stdin());
            let writer = io::stdout();
            dap::session::run(reader, writer, bazel_path)
        }
    }
}
