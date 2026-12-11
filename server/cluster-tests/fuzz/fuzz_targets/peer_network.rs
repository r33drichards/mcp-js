#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../tests/support/peer_sim.rs"]
mod peer_sim;

fuzz_target!(|data: &[u8]| {
    peer_sim::run_fault_case(data);
});
