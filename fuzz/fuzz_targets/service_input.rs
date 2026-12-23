#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| poe_trade_tracker_adapter::inbound::http::api::fuzzing::service_input(data));
