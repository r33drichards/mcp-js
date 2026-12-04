use std::sync::Once;

pub fn ensure_v8() {
    static INIT: Once = Once::new();
    INIT.call_once(server::engine::initialize_v8);
}
