use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    pluto_cli::runtime::run().await
}
