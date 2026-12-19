//! Conn CLI command implementations registered with `laravel-rust`.

use laravel::console::Commands;

pub mod auth;
pub mod pair;
pub mod thread;

pub fn register(commands: &mut Commands) {
    commands.add::<pair::PairCommand>();
    commands.add::<auth::AuthCommand>();
    commands.add::<thread::ThreadCommand>();
}
