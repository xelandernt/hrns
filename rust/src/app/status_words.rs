//! Words the status bar shows while the agent is running a turn.

use web_time::{SystemTime, UNIX_EPOCH};

/// The pool the running-state word is drawn from, one word per turn.
///
/// Add words here. The status bar lower-cases them under a travelling capital;
/// the sidebar prints them as written. The word's width is reserved before any
/// other status field, so keep entries short.
pub(super) const STREAMING_WORDS: &[&str] = &[
    "Streaming",
    "Cooking",
    "Clauding",
    "Grinding",
    "Gpt-ing",
    "Deepseeking",
    "Qwening",
    "Premoving",
    "Scrying",
    "Vibing",
    "Juicing",
    "Pondering",
    "Gaming",
    "Farming",
    "Questing",
    "Looting",
    "Crafting",
    "Leveling",
    "Buffing",
    "Kiting",
    "Speedrunning",
    "Theorycrafting",
    "Clutching",
    "Tryharding",
    "Strafing",
    "Auramaxxing",
    "Slaying",
    "Yapping",
    "Rizzing",
    "Serving",
    "Bussin",
    "Stanning",
    "Yassifying",
    "Locking in",
    "Touching grass",
    "Manifesting",
    "Yeeting",
    "Flexing",
    "Daydreaming",
    "Woolgathering",
    "Brainstorming",
    "Scheming",
    "Hypothesizing",
    "Reckoning",
    "Fathoming",
    "Divining",
    "Sleuthing",
    "Untangling",
    "Extrapolating",
    "Triangulating",
    "Basting",
    "Braising",
    "Steeping",
    "Toasting",
    "Pickling",
    "Distilling",
    "Sifting",
    "Whittling",
    "Soldering",
    "Weaving",
    "Chiseling",
    "Sculpting",
    "Calibrating",
    "Alchemizing",
    "Bamboozling",
    "Hornswoggling",
    "Galumphing",
    "Yodeling",
    "Juggling",
    "Sauntering",
    "Dawdling",
    "Zhuzhing",
    "Grokking",
    "Yak shaving",
    "Rubber-ducking",
    "Planking",
    "Rickrolling",
    "Pwning",
    "Roflcoptering",
    "Nom-nomming",
    "Chillaxing",
    "Yolo-ing",
    "Humblebragging",
    "Fangirling",
    "Brunching",
    "Leeroying",
    "Dabbing",
    "Winning",
];

const FALLBACK: &str = "Streaming";

/// Picks a word for a new turn, avoiding `previous` when the pool allows it.
pub(super) fn pick(previous: &str) -> &'static str {
    let others = || {
        STREAMING_WORDS
            .iter()
            .copied()
            .filter(|word| *word != previous)
    };
    let count = others().count();
    if count == 0 {
        return STREAMING_WORDS.first().copied().unwrap_or(FALLBACK);
    }
    // Turns start on user input, so the clock's milliseconds are seed enough.
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let index = usize::try_from(millis % count as u128).unwrap_or(0);
    others().nth(index).unwrap_or(FALLBACK)
}
