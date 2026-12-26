//! One-time codes in mirrored notifications, found on this PC by `otpnano` (no network). The rest
//! of the crate sees only [`OneTimeCode`]. A code is a suggestion: nothing submits it, and neither
//! it nor the message text is ever logged or saved.

/// A code `otpnano` is confident about (0.8 or more).
#[derive(Clone, Debug, PartialEq)]
pub struct OneTimeCode {
    /// Ready to paste: digit codes lose their spaces and dashes, letter codes keep their dashes.
    pub code: String,
    /// 0 to 1.
    pub confidence: f32,
}

impl OneTimeCode {
    /// The digits Windows' own Copy button can copy: 4 to 10 of them, nothing else.
    pub fn windows_copyable(&self) -> Option<&str> {
        let c = self.code.as_str();
        ((4..=10).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_digit())).then_some(c)
    }
}

/// `title` and `body` exactly as the phone sent them. Runs the models on this thread: median
/// 0.4 ms, a few ms for long text, more on the first call (the models load once).
pub fn find(title: &str, body: &str) -> Option<OneTimeCode> {
    otpnano::extract(&otpnano::Message {
        title,
        text: body,
        html: "",
    })
    .map(|o| OneTimeCode {
        code: o.code,
        confidence: o.confidence,
    })
}

/// [`find`] from the notification driver's task: on the multi-thread runtime the worker hands its
/// other tasks off while the models run.
pub fn find_blocking(title: &str, body: &str) -> Option<OneTimeCode> {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| find(title, body))
        }
        _ => find(title, body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(title: &str, body: &str) -> Option<String> {
        find(title, body).map(|o| o.code)
    }

    #[test]
    fn finds_the_code_in_everyday_messages() {
        assert_eq!(
            code(
                "Acme",
                "Your verification code is 482913. It expires in 10 minutes."
            )
            .as_deref(),
            Some("482913")
        );
        assert_eq!(
            code(
                "",
                "Your login code is 482-913. Do not share it with anyone."
            )
            .as_deref(),
            Some("482913")
        );
        assert_eq!(
            code("", "G-482913 is your Google verification code.").as_deref(),
            Some("482913")
        );
        assert_eq!(
            code(
                "Sign in",
                "Use this code to sign in:\n\nXK4F-9QPL\n\nIt expires in 10 minutes."
            )
            .as_deref(),
            Some("XK4F-9QPL")
        );
    }

    #[test]
    fn stays_quiet_without_a_code() {
        assert_eq!(
            code(
                "Order shipped",
                "Your order 482913 has shipped and arrives Tuesday."
            ),
            None
        );
        assert_eq!(code("Mum", "Dinner at 7? Bring the cake"), None);
        assert_eq!(code("", ""), None);
    }

    #[test]
    fn a_missing_title_or_body_is_fine() {
        assert_eq!(
            code("", "Your verification code is 482913.").as_deref(),
            Some("482913")
        );
        assert_eq!(
            code("Your verification code is 482913", "").as_deref(),
            Some("482913")
        );
        assert_eq!(code("Acme", ""), None);
        assert_eq!(code("", "   \n\n "), None);
    }

    #[test]
    fn only_4_to_10_digits_are_copyable_by_windows() {
        let c = |s: &str| OneTimeCode {
            code: s.into(),
            confidence: 0.9,
        };
        assert_eq!(c("482913").windows_copyable(), Some("482913"));
        assert_eq!(c("4829").windows_copyable(), Some("4829"));
        assert_eq!(c("4829134829").windows_copyable(), Some("4829134829"));
        for no in [
            "482",
            "48291348291",
            "XK4F-9QPL",
            "48A913",
            "482-913",
            "４８２９１３",
            "",
        ] {
            assert_eq!(c(no).windows_copyable(), None, "{no}");
        }
    }

    #[test]
    fn works_from_the_driver_runtime_and_from_a_plain_thread() {
        let msg = "Your verification code is 482913. It expires in 10 minutes.";
        assert_eq!(
            find_blocking("Acme", msg).map(|o| o.code).as_deref(),
            Some("482913")
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let got = rt.block_on(async { find_blocking("Acme", msg).map(|o| o.code) });
        assert_eq!(got.as_deref(), Some("482913"));
        // a current-thread runtime cannot block_in_place; it runs inline there
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let got = rt.block_on(async { find_blocking("Acme", msg).map(|o| o.code) });
        assert_eq!(got.as_deref(), Some("482913"));
    }
}
