#[tokio::main]
async fn main() {
    if let Err(error) = mcv_cli::run_server().await {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
