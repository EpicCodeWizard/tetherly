//! Work that needs no phone: the one-time-code models that run on every notification.

use crate::rig::Opts;
use crate::stat::Rec;
use std::time::Instant;

/// Made-up notification texts, with and without a code.
const TEXTS: &[(&str, &str)] = &[
    ("Example Bank", "Your verification code is 482913. It expires in 10 minutes."),
    ("Messages", "G-739201 is your Example verification code."),
    ("Mail", "Use 55 01 92 to sign in to your account at example.com"),
    ("Messages", "Lunch at 12:30? I can book a table for 4."),
    ("Calendar", "Standup in 15 minutes, room 204"),
    ("Example Pay", "You paid $48.20 to Corner Cafe. Balance: $1,204.11"),
    ("Messages", "Your parcel 1Z999AA10123456784 arrives today between 2 and 4 pm"),
    ("Authenticator", "Sign-in code: 9F4-K2Q"),
    ("Messages", "Call me back at 555-0142 when you can"),
    ("Example Air", "Flight EX204 boards at gate 12. Confirmation QK7P2M."),
];

pub fn run(rec: &Rec, o: &Opts) {
    let s = "notifications cpu";
    let t = Instant::now();
    std::hint::black_box(otpnano::best(&otpnano::Message::new("Example", "code 482913")));
    rec.us(s, "cold: first one-time-code pass (models loaded)", t.elapsed());
    for _ in 0..o.n(200) {
        for (title, text) in TEXTS {
            let m = otpnano::Message::new(title, text);
            let t = Instant::now();
            std::hint::black_box(otpnano::best(&m));
            rec.us(s, "one-time-code pass per notification", t.elapsed());
        }
    }
}
