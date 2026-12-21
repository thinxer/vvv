//! Start the standalone PVG service or its per-boot renderer process.
fn main() -> anyhow::Result<()> {
    vvv_pvg::run()
}
