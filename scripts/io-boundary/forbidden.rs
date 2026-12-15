// Compile-fail fixture. Do not run. Renaming an import must not bypass a lint.
// Model the external macro's resolved path without compiling or starting V8.
#![crate_name = "deno_core"]
#[macro_export]
macro_rules! extension {
    ($name:ident) => {
        pub mod $name {}
    };
}

use crate::extension as register;
use std::fs::read as read_bytes;
use std::net::TcpStream;
use std::process::Command as Shell;
use std::time::SystemTime;

register!(unregistered);

fn main() {
    let _ = read_bytes("fixture");
    let _ = TcpStream::connect("localhost:0");
    let _ = Shell::new("example");
    let _ = SystemTime::now();
}
