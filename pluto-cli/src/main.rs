#[tokio::main]
async fn main() {
    std::process::exit(pluto_cli::runtime::run().await);
}
