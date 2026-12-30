fn main() {
    let source = "src/control_runtime/real8_pack.c";
    println!("cargo:rerun-if-changed={source}");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("arm")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
    {
        let prd = "src/control_runtime";
        for name in ["prd.h", "prd_plan.c", "prd_run.c", "prd_bridge.c"] {
            println!("cargo:rerun-if-changed={prd}/{name}");
        }
        println!("cargo:rerun-if-changed=../../obs-dma/obs_prd1.h");
        cc::Build::new().include("../../obs-dma")
            .files(["prd_plan.c","prd_run.c","prd_bridge.c"].map(|f| format!("{prd}/{f}")))
            .flag("-mcpu=cortex-a9").flag("-mfpu=neon").compile("products");
        cc::Build::new().file(source).flag("-mcpu=cortex-a9").flag("-mfpu=neon").compile("real8_pack");
    }
}
