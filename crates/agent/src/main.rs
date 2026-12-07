//! The Orbit Omega node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

mod executor;
mod observer;

fn main() {
    observer::start();
    executor::start();
}
