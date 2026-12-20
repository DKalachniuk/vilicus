fn main() -> anyhow::Result<()> {
    vilicus_web::cli(std::env::args().skip(1))
}
