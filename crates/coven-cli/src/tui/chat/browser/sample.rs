//! Fixed, visibly labelled example. Nothing here represents a real CI result.
pub(super) struct Check {
    pub name: &'static str,
    pub os: &'static str,
    pub duration: &'static str,
    pub passed: bool,
    pub log: &'static str,
    pub task: &'static str,
}
pub(super) const CHECKS: [Check; 8] = [
    Check {
        name: "Session recovery",
        os: "Windows",
        duration: "1m 31s",
        passed: false,
        log: "restore_session › reopen\nexpected: draft retained\nreceived: empty draft",
        task: "Restore the draft on reconnect, then repeat the session test.",
    },
    Check {
        name: "Unicode input",
        os: "Linux",
        duration: "0m 35s",
        passed: false,
        log: "paste_unicode › cursor\nexpected: column 19\nreceived: column 20",
        task: "Check wide characters in an 80-column shell.",
    },
    Check {
        name: "Native build",
        os: "macOS",
        duration: "6m 42s",
        passed: true,
        log: "build › arm64\nexit 0 · 402 s",
        task: "Review the macOS build log.",
    },
    Check {
        name: "Daemon reconnect",
        os: "Linux",
        duration: "2m 03s",
        passed: true,
        log: "reconnect › same session\nrequests repeated: 0",
        task: "Verify the reconnect record.",
    },
    Check {
        name: "Reply inspector",
        os: "macOS",
        duration: "1m 12s",
        passed: true,
        log: "reply_ref › matched\nreceipt_ref › matched",
        task: "Review the inspector receipt.",
    },
    Check {
        name: "Keyboard shortcuts",
        os: "Windows",
        duration: "0m 49s",
        passed: true,
        log: "keys › 3/3 passed\nfocus restored",
        task: "Check focus after closing a page.",
    },
    Check {
        name: "Source navigation",
        os: "Linux",
        duration: "0m 28s",
        passed: true,
        log: "history › 2/2 passed\nposition restored",
        task: "Review source history.",
    },
    Check {
        name: "Stop and resume",
        os: "macOS",
        duration: "1m 06s",
        passed: true,
        log: "stop › acknowledged\nreopen › ready",
        task: "Check the stop event.",
    },
];
pub(super) const RUNS: [u64; 32] = [
    285, 230, 248, 320, 260, 285, 362, 297, 270, 261, 208, 231, 315, 354, 297, 270, 326, 380, 338,
    307, 256, 237, 294, 332, 375, 348, 415, 359, 340, 394, 447, 402,
];
