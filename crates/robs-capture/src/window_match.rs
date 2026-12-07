//! OBS-compatible window identifier encoding and priority-based window matching.
//!
//! OBS Studio serializes window capture targets as `title:class:exe` with `#` escaped
//! to `#22` and `:` escaped to `#3A`. When re-acquiring a window across title changes
//! or relaunches, [`find_best_window`] scores live candidates using [`window_rating`]
//! according to [`WindowMatchPriority`], falling back from generic framework window
//! classes (such as Chromium or SDL) to title and executable matching.

use crate::traits::WindowMatchPriority;

/// Well-known generic UI-framework window classes shared by many distinct applications.
///
/// When [`WindowMatchPriority::Class`] is requested for one of these classes, matching
/// on class alone is ambiguous, so ranking falls back to title and executable matching.
const GENERIC_WINDOW_CLASSES: &[&str] = &[
    "Chrome_WidgetWin_0",
    "Chrome_WidgetWin_1",
    "Chrome_WidgetWin_2",
    "SDL_app",
    "ApplicationFrameWindow",
    "MozillaWindowClass",
    "Qt5QWindowIcon",
    "Qt6QWindowIcon",
    "GLFW30",
    "SunAwtFrame",
    "UnityWndClass",
    "UnrealWindow",
    "Windows.UI.Core.CoreWindow",
];

/// A live desktop window candidate evaluated during target matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowCandidate {
    /// Current window title text.
    pub title: String,
    /// Platform window class name (for example, Win32 `WNDCLASS`).
    pub class_name: String,
    /// Executable file name owning the window (for example, `"demo.exe"`).
    pub executable: String,
    /// Operating system process identifier owning the window.
    pub pid: u32,
}

/// Returns `true` if `class_name` is a known generic framework class (case-insensitive).
#[must_use]
pub fn is_generic_class(class_name: &str) -> bool {
    GENERIC_WINDOW_CLASSES
        .iter()
        .any(|generic| generic.eq_ignore_ascii_case(class_name))
}

/// Escapes a single component (`#` -> `#22`, `:` -> `#3A`) for OBS window ID serialization.
fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '#' => out.push_str("#22"),
            ':' => out.push_str("#3A"),
            other => out.push(other),
        }
    }
    out
}

/// Unescapes a single OBS window ID component (`#22` -> `#`, `#3A` / `#3a` -> `:`).
fn decode_component(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = String::with_capacity(encoded.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'#' && i + 2 < bytes.len() {
            let h1 = bytes[i + 1];
            let h2 = bytes[i + 2];
            if h1 == b'2' && h2 == b'2' {
                out.push('#');
                i += 3;
                continue;
            }
            if h1 == b'3' && (h2 == b'A' || h2 == b'a') {
                out.push(':');
                i += 3;
                continue;
            }
        }

        // Preserve full UTF-8 scalar values cleanly.
        let ch = encoded[i..].chars().next().expect("valid UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Serializes a `(title, class, exe)` triple into the OBS `title:class:exe` window ID format.
///
/// Escapes `#` as `#22` and `:` as `#3A` within each component so that the three fields
/// are unambiguously delimited by literal `:` characters.
#[must_use]
pub fn encode_window_id(title: &str, class: &str, exe: &str) -> String {
    format!(
        "{}:{}:{}",
        encode_component(title),
        encode_component(class),
        encode_component(exe)
    )
}

/// Parses an OBS `title:class:exe` window ID string back into `(title, class, exe)`.
///
/// Returns `None` if `encoded` does not contain exactly three `:`-delimited components.
#[must_use]
pub fn decode_window_id(encoded: &str) -> Option<(String, String, String)> {
    let mut parts = encoded.split(':');
    let title = parts.next()?;
    let class = parts.next()?;
    let exe = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    Some((
        decode_component(title),
        decode_component(class),
        decode_component(exe),
    ))
}

/// Computes a case-insensitive similarity tiebreaker in `0..=255` between two window titles.
///
/// Rewards shared prefixes and shared suffixes (common for document/browser titles such as
/// `"Tab A - Browser"` vs. `"Tab B - Browser"`).
fn title_similarity(candidate_lower: &str, target_lower: &str) -> u32 {
    if candidate_lower.is_empty() || target_lower.is_empty() {
        return 0;
    }

    let cand_chars: Vec<char> = candidate_lower.chars().collect();
    let targ_chars: Vec<char> = target_lower.chars().collect();
    let max_len = cand_chars.len().max(targ_chars.len());
    if max_len == 0 {
        return 0;
    }

    let prefix_len = cand_chars
        .iter()
        .zip(targ_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let suffix_len = cand_chars
        .iter()
        .rev()
        .zip(targ_chars.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let overlap = (prefix_len + suffix_len).min(max_len);
    let mut score = ((overlap * 200) / max_len) as u32;

    if candidate_lower.contains(target_lower) || target_lower.contains(candidate_lower) {
        score = score.saturating_add(55);
    }

    score.min(255)
}

/// Computes an OBS-compatible priority match rating for a single [`WindowCandidate`].
///
/// Returns `0` when the candidate does not satisfy the minimum matching criteria for
/// `priority` (for example, an unrelated window or a generic-class-only coincidence).
/// Higher non-zero values indicate better matches.
#[must_use]
pub fn window_rating(
    candidate: &WindowCandidate,
    target_title: &str,
    target_class: &str,
    target_exe: &str,
    priority: WindowMatchPriority,
) -> u32 {
    let cand_title_lc = candidate.title.to_lowercase();
    let target_title_lc = target_title.to_lowercase();

    let title_ci = !target_title.is_empty() && cand_title_lc == target_title_lc;
    let title_cs = !target_title.is_empty() && candidate.title == target_title;

    let class_ci = !target_class.is_empty() && candidate.class_name.eq_ignore_ascii_case(target_class);
    let class_cs = !target_class.is_empty() && candidate.class_name == target_class;

    let exe_ci = !target_exe.is_empty() && candidate.executable.eq_ignore_ascii_case(target_exe);
    let exe_cs = !target_exe.is_empty() && candidate.executable == target_exe;

    let generic = is_generic_class(target_class);
    let effective_priority = match priority {
        WindowMatchPriority::Class if generic => WindowMatchPriority::Title,
        other => other,
    };

    match effective_priority {
        WindowMatchPriority::Title => {
            if generic {
                // Never match solely on a shared generic class like Chrome_WidgetWin_1 or SDL_app.
                if !title_ci && !exe_ci {
                    return 0;
                }
            } else if !title_ci && !class_ci && !exe_ci {
                return 0;
            }

            let mut score = 0u32;
            if title_ci {
                score += 1_000_000;
                if title_cs {
                    score += 1_000;
                }
            }
            if exe_ci {
                score += 100_000;
                if exe_cs {
                    score += 100;
                }
            }
            if class_ci {
                if generic {
                    score += 5_000;
                } else {
                    score += 10_000;
                    if class_cs {
                        score += 10;
                    }
                }
            }
            if !title_ci && (exe_ci || (class_ci && !generic)) {
                score += title_similarity(&cand_title_lc, &target_title_lc);
            }
            score
        }
        WindowMatchPriority::Class => {
            if !class_ci && !exe_ci && !title_ci {
                return 0;
            }

            let mut score = 0u32;
            if class_ci {
                score += 1_000_000;
                if class_cs {
                    score += 1_000;
                }
            }
            if exe_ci {
                score += 100_000;
                if exe_cs {
                    score += 100;
                }
            }
            if title_ci {
                score += 10_000;
                if title_cs {
                    score += 10;
                }
            } else if class_ci || exe_ci {
                score += title_similarity(&cand_title_lc, &target_title_lc);
            }
            score
        }
        WindowMatchPriority::Executable => {
            if !exe_ci {
                return 0;
            }

            let mut score = 1_000_000u32;
            if exe_cs {
                score += 1_000;
            }
            if class_ci {
                score += if generic { 50_000 } else { 100_000 };
                if class_cs {
                    score += 100;
                }
            }
            if title_ci {
                score += 10_000;
                if title_cs {
                    score += 10;
                }
            } else {
                score += title_similarity(&cand_title_lc, &target_title_lc);
            }
            score
        }
    }
}

/// Selects the highest-rated matching window from `candidates` using [`window_rating`].
///
/// Returns `None` if `candidates` is empty or if no candidate achieves a non-zero rating.
/// Ties preserve the earliest candidate in `candidates`.
#[must_use]
pub fn find_best_window<'a>(
    candidates: &'a [WindowCandidate],
    target_title: &str,
    target_class: &str,
    target_exe: &str,
    priority: WindowMatchPriority,
) -> Option<&'a WindowCandidate> {
    let mut best: Option<(&'a WindowCandidate, u32)> = None;

    for candidate in candidates {
        let rating = window_rating(candidate, target_title, target_class, target_exe, priority);
        if rating == 0 {
            continue;
        }
        match best {
            Some((_, best_rating)) if rating <= best_rating => {}
            _ => best = Some((candidate, rating)),
        }
    }

    best.map(|(candidate, _)| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(title: &str, class_name: &str, executable: &str, pid: u32) -> WindowCandidate {
        WindowCandidate {
            title: title.into(),
            class_name: class_name.into(),
            executable: executable.into(),
            pid,
        }
    }

    #[test]
    fn encode_and_decode_window_id_roundtrip() {
        let cases = [
            ("Demo Window", "DemoClass", "demo.exe"),
            ("Title: With: Colons", "Class#Hash", "app:1#2.exe"),
            ("#22 and #3A literals", "#3A:#22", "weird##::.exe"),
            ("", "", ""),
            ("日本語: タイトル #1", "Qt6QWindowIcon", "editor.exe"),
        ];

        for (title, class, exe) in cases {
            let encoded = encode_window_id(title, class, exe);
            // Must contain exactly two unescaped colon delimiters.
            assert_eq!(encoded.matches(':').count(), 2, "encoded={encoded}");
            let decoded = decode_window_id(&encoded).expect("valid encoded id");
            assert_eq!(
                decoded,
                (title.to_string(), class.to_string(), exe.to_string())
            );
        }
    }

    #[test]
    fn encode_uses_exact_obs_escape_tokens() {
        assert_eq!(
            encode_window_id("A:B#C", "Cls", "app.exe"),
            "A#3AB#22C:Cls:app.exe"
        );
    }

    #[test]
    fn decode_handles_lowercase_hex_and_rejects_malformed_field_counts() {
        assert_eq!(
            decode_window_id("A#3ab#22c:Cls:app.exe"),
            Some(("A:b#c".into(), "Cls".into(), "app.exe".into()))
        );
        // Unknown # sequences pass through intact without panicking.
        assert_eq!(
            decode_window_id("Hello#FF#:Cls:app.exe"),
            Some(("Hello#FF#".into(), "Cls".into(), "app.exe".into()))
        );
        assert_eq!(decode_window_id("only_one"), None);
        assert_eq!(decode_window_id("two:parts"), None);
        assert_eq!(decode_window_id("too:many:parts:here"), None);
    }

    #[test]
    fn priority_class_prefers_same_class_even_when_title_changes() {
        let candidates = [
            cand("Untitled - Notepad", "OtherClass", "other.exe", 1),
            cand("notes.txt - Notepad", "Notepad", "notepad.exe", 2),
        ];

        let matched = find_best_window(
            &candidates,
            "Untitled - Notepad",
            "Notepad",
            "notepad.exe",
            WindowMatchPriority::Class,
        )
        .expect("should match");
        assert_eq!(matched.pid, 2);
    }

    #[test]
    fn priority_title_prefers_exact_title_over_class_and_exe() {
        let candidates = [
            cand("notes.txt - Notepad", "Notepad", "notepad.exe", 1),
            cand("Untitled - Notepad", "OtherClass", "other.exe", 2),
        ];

        let matched = find_best_window(
            &candidates,
            "Untitled - Notepad",
            "Notepad",
            "notepad.exe",
            WindowMatchPriority::Title,
        )
        .expect("should match");
        assert_eq!(matched.pid, 2);
    }

    #[test]
    fn priority_executable_requires_exe_match_and_breaks_ties_by_class_and_title() {
        let candidates = [
            cand("Target Title", "TargetClass", "other.exe", 1),
            cand("Different Title", "DifferentClass", "target.exe", 2),
            cand("Different Title", "TargetClass", "target.exe", 3),
            cand("Target Title", "TargetClass", "target.exe", 4),
        ];

        let best_all = find_best_window(
            &candidates,
            "Target Title",
            "TargetClass",
            "target.exe",
            WindowMatchPriority::Executable,
        )
        .expect("should match pid 4");
        assert_eq!(best_all.pid, 4);

        // Even with only different class & title, same exe beats exact title+class on wrong exe.
        let best_exe_only = find_best_window(
            &candidates[0..2],
            "Target Title",
            "TargetClass",
            "target.exe",
            WindowMatchPriority::Executable,
        )
        .expect("should match pid 2");
        assert_eq!(best_exe_only.pid, 2);

        // If target exe is absent, Executable priority returns None.
        let none = find_best_window(
            &candidates[0..1],
            "Target Title",
            "TargetClass",
            "target.exe",
            WindowMatchPriority::Executable,
        );
        assert!(none.is_none());
    }

    #[test]
    fn generic_chrome_and_sdl_classes_fallback_to_title_and_exe() {
        assert!(is_generic_class("Chrome_WidgetWin_1"));
        assert!(is_generic_class("chrome_widgetwin_1"));
        assert!(is_generic_class("SDL_app"));
        assert!(!is_generic_class("Notepad"));

        // Two Chromium/Electron windows sharing Chrome_WidgetWin_1.
        let candidates = [
            cand("Discord", "Chrome_WidgetWin_1", "discord.exe", 10),
            cand("Docs - Google Chrome", "Chrome_WidgetWin_1", "chrome.exe", 20),
            cand("Stream - Google Chrome", "Chrome_WidgetWin_1", "chrome.exe", 30),
        ];

        // Exact Chrome tab wins under Class priority despite generic class.
        let matched = find_best_window(
            &candidates,
            "Stream - Google Chrome",
            "Chrome_WidgetWin_1",
            "chrome.exe",
            WindowMatchPriority::Class,
        )
        .expect("should pick matching Chrome tab");
        assert_eq!(matched.pid, 30);

        // When only Discord is open, a VS Code target with Chrome_WidgetWin_1 must NOT match Discord.
        let unrelated = find_best_window(
            &candidates[0..1],
            "Visual Studio Code",
            "Chrome_WidgetWin_1",
            "code.exe",
            WindowMatchPriority::Class,
        );
        assert!(unrelated.is_none());

        // SDL_app fallback selects the matching game by title/exe rather than first SDL_app window.
        let sdl_windows = [
            cand("Game One", "SDL_app", "game1.exe", 100),
            cand("Game Two", "SDL_app", "game2.exe", 200),
        ];
        let matched_sdl = find_best_window(
            &sdl_windows,
            "Game Two",
            "SDL_app",
            "game2.exe",
            WindowMatchPriority::Class,
        )
        .expect("should match Game Two");
        assert_eq!(matched_sdl.pid, 200);
    }

    #[test]
    fn case_insensitive_matching_prefers_exact_case_on_ties() {
        let candidates = [
            cand("demo window", "democlass", "DEMO.EXE", 1),
            cand("Demo Window", "DemoClass", "demo.exe", 2),
        ];

        // Single case-differing candidate still matches.
        let ci_match = find_best_window(
            &candidates[0..1],
            "Demo Window",
            "DemoClass",
            "demo.exe",
            WindowMatchPriority::Class,
        )
        .expect("case-insensitive match");
        assert_eq!(ci_match.pid, 1);

        // Exact case ranks higher when both exist.
        let exact_match = find_best_window(
            &candidates,
            "Demo Window",
            "DemoClass",
            "demo.exe",
            WindowMatchPriority::Class,
        )
        .expect("exact-case tiebreak");
        assert_eq!(exact_match.pid, 2);
    }

    #[test]
    fn title_similarity_breaks_ties_when_window_title_drifts() {
        let candidates = [
            cand("Completely Unrelated", "Chrome_WidgetWin_1", "chrome.exe", 1),
            cand("Settings - Google Chrome", "Chrome_WidgetWin_1", "chrome.exe", 2),
        ];

        let matched = find_best_window(
            &candidates,
            "Dashboard - Google Chrome",
            "Chrome_WidgetWin_1",
            "chrome.exe",
            WindowMatchPriority::Class,
        )
        .expect("should pick window sharing suffix");
        assert_eq!(matched.pid, 2);
    }

    #[test]
    fn empty_candidates_returns_none() {
        assert!(
            find_best_window(&[], "A", "B", "c.exe", WindowMatchPriority::Class).is_none()
        );
    }
}
