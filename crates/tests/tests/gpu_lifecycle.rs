//! The shared context's life: users joining and leaving, the warm hold, bounded release with
//! the keepalive running, no context left behind. Skips without an NVIDIA driver.

use gpu_nvidia::*;
use std::time::{Duration, Instant};

fn opts() -> ContextOptions {
    ContextOptions::default()
}

/// One test: the context is process-wide, so the steps must not interleave.
#[test]
fn shared_context_lifecycle() {
    if Gpu::acquire(&opts()).is_err() {
        eprintln!("skipped: no CUDA device");
        return;
    }
    assert!(
        wait_released(Duration::from_secs(5)),
        "the probe's context was not released"
    );
    assert_eq!(live_contexts(), 0);

    let created0 = contexts_created();
    let a = Gpu::acquire(&opts()).unwrap();
    assert_eq!(live_contexts(), 1);
    assert_eq!(contexts_created(), created0 + 1);
    assert!(!a.context().is_null());
    assert!(a.wait_setup(Duration::from_secs(30)).is_some());
    let ka_a = a.keepalive(KeepaliveConfig::new("first", KeepaliveMode::Yield));
    ka_a.note_picture();
    let sa = a.stream(StreamPriority::Highest).unwrap();

    // a second user joins: same context, its own stream
    let b = Gpu::acquire(&opts()).unwrap();
    assert_eq!(b.context(), a.context());
    assert_eq!(contexts_created(), created0 + 1);
    let sb = b.stream(StreamPriority::Default).unwrap();
    assert_ne!(sa.raw(), sb.raw());
    let ka_b = b.keepalive(KeepaliveConfig {
        warm_before_first_picture: false,
        ..KeepaliveConfig::new("second", KeepaliveMode::Kernel)
    });
    ka_b.note_picture();
    for _ in 0..50 {
        ka_a.frame_begin();
        ka_b.frame_begin();
        std::thread::sleep(Duration::from_millis(1));
        ka_b.frame_end();
        ka_a.frame_end();
    }
    std::thread::sleep(Duration::from_millis(200)); // the keepalive runs (yield wins over kernel)
    assert!(
        b.keepalive_status().contains("2 user(s)"),
        "{}",
        b.keepalive_status()
    );

    // the second leaves while the first runs: prompt, context stays
    let t = Instant::now();
    ka_b.frame_begin(); // left bracketed on purpose: leaving releases it
    drop(ka_b);
    drop(sb);
    drop(b);
    assert!(
        t.elapsed() < Duration::from_millis(100),
        "leaving took {:?}",
        t.elapsed()
    );
    assert_eq!(live_contexts(), 1);
    {
        let _cur = a.push();
        assert!(thread_has_context());
    }
    assert!(!thread_has_context(), "push left the context current");
    ka_a.note_picture();
    std::thread::sleep(Duration::from_millis(100));

    let t = Instant::now();
    drop(ka_a);
    drop(sa);
    drop(a);
    assert!(
        t.elapsed() < RELEASE_WAIT + Duration::from_millis(200),
        "release took {:?}",
        t.elapsed()
    );
    assert!(wait_released(Duration::from_secs(2)));
    assert_eq!(live_contexts(), 0);

    let c = Gpu::acquire(&opts()).unwrap();
    assert_eq!(contexts_created(), created0 + 2);
    {
        let _b = c.bind_thread();
        assert!(thread_has_context());
    }
    assert!(
        !thread_has_context(),
        "bind_thread left the context current"
    );
    std::thread::scope(|s| {
        s.spawn(|| {
            let _scope = current_scope();
            c.make_current();
            assert!(thread_has_context());
        })
        .join()
        .unwrap();
    });
    // last user leaves with the kernel keepalive busy: still bounded
    let k = c.keepalive(KeepaliveConfig::new("kernel", KeepaliveMode::Kernel));
    k.note_picture();
    std::thread::sleep(Duration::from_millis(150));
    let t = Instant::now();
    drop(k);
    drop(c);
    assert!(
        t.elapsed() < RELEASE_WAIT + Duration::from_millis(200),
        "release took {:?}",
        t.elapsed()
    );
    assert!(wait_released(Duration::from_secs(3)));

    // warm hold: users come and go without a new context
    let report = warm_process().unwrap();
    eprintln!("{report}");
    assert!(report.contains("nvcuvid loaded"), "{report}");
    let created = contexts_created();
    for _ in 0..3 {
        let g = Gpu::acquire(&opts()).unwrap();
        let k = g.keepalive(KeepaliveConfig::new("user", KeepaliveMode::Yield));
        k.note_picture();
        drop(k);
        drop(g);
        assert_eq!(live_contexts(), 1, "the warm hold keeps the context");
    }
    assert_eq!(contexts_created(), created);
    assert!(release_warm());
    assert!(!release_warm());
    assert!(wait_released(Duration::from_secs(2)));
    assert_eq!(live_contexts(), 0);

    std::thread::scope(|s| {
        for i in 0..8 {
            s.spawn(move || {
                for _ in 0..5 {
                    let g = Gpu::acquire(&opts()).unwrap();
                    let st = g.stream(StreamPriority::Default).unwrap();
                    let k = g.keepalive(KeepaliveConfig::new(
                        &format!("t{i}"),
                        KeepaliveMode::Kernel,
                    ));
                    k.note_picture();
                    std::thread::sleep(Duration::from_millis(3));
                    drop(k);
                    drop(st);
                    drop(g);
                }
            });
        }
    });
    assert!(wait_released(Duration::from_secs(5)));
    assert_eq!(live_contexts(), 0);
}
