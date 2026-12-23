#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| poe_trade_tracker_adapter::outbound::trade::fuzzing::items_response(data));
