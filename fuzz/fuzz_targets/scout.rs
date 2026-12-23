#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| poe_trade_tracker_adapter::outbound::rates::scout_fuzzing::scout(data));
