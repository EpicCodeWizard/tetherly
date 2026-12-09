//! The parser bench (was the h264-params `bench` example); ignored unless asked for.

#[test]
#[ignore = "bench: run with --release -- --ignored --nocapture"]
fn bench() {
    let rounds = std::env::var("H264_BENCH_ROUNDS").ok().and_then(|a| a.parse().ok()).unwrap_or(5);
    tetherly_tests::h264::bench::run(rounds, &mut |l| println!("{l}"));
}
