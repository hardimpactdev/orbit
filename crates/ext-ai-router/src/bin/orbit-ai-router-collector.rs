//! The AI Router collector, run as the node Process `ai-router-collector`. It takes its configuration from the
//! environment the Process sets and accepts no arguments.

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(orbit_ext_ai_router::collector_main(&arguments));
}
