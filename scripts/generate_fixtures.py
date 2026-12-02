#!/usr/bin/env python3
"""Generate entirely fictional Markdown diary entries for development and testing.

Every person, place, project and event produced by this script is invented.
The output is a flat directory of ``YYYY-MM-DD.md`` files, directly usable by
the diary's importer.

Examples:

    # Small set used by the test-suite (committed to the repository)
    python3 scripts/generate_fixtures.py tests/fixtures/sample --start 2022-11-01 --end 2025-02-28 --seed 7

    # ~10 years for performance testing (keep it out of the repository)
    python3 scripts/generate_fixtures.py target/fixtures/large --start 2016-12-01 --end 2026-11-29

    # Add a few distractor files (bad dates, unrelated files) for import testing
    python3 scripts/generate_fixtures.py /tmp/x --noise

The generator is deterministic for a given seed and date range.
"""

from __future__ import annotations

import argparse
import datetime as dt
import os
import random
import sys

# ---------------------------------------------------------------------------
# Recurring themes. Each theme has a vocabulary of sentences that recur over
# the years so that full-text search, semantic search, related entries and
# topic clustering have something meaningful to find.
# ---------------------------------------------------------------------------

THEMES: dict[str, dict] = {
    "running": {
        "headings": ["Morning run", "Training log", "Long run", "Intervals"],
        "sentences": [
            "Ran {n} kilometres along the canal path before breakfast; legs felt heavy for the first two.",
            "Intervals at the track: six repeats of 800 metres, the last one painfully slow.",
            "The left knee is complaining again after the long run, so I iced it and stretched for twenty minutes.",
            "Signed up for the autumn half marathon. Training plan starts next Monday.",
            "Easy recovery jog in the rain. Nobody else on the river path, just herons.",
            "New running shoes finally arrived. They feel springy, maybe too springy.",
            "Hit a personal best on the 10k loop today — {n} seconds faster than in spring.",
            "Skipped the run because of shin splints. Foam roller and a lot of grumbling instead.",
            "Race day! Crowded start, steady pacing, and a sprint finish I did not know I had in me.",
            "Running club met at the old lighthouse; Tomasz set a brutal pace up the hill.",
        ],
        "lists": [["warm-up 10 min", "6 × 800 m @ threshold", "cool-down 10 min"],
                  ["stretch calves", "ice the knee", "book physio"]],
    },
    "garden": {
        "headings": ["Garden notes", "Allotment", "In the garden"],
        "sentences": [
            "Spent the afternoon at the allotment pulling bindweed from around the raspberry canes.",
            "The tomatoes are finally ripening; the yellow pear ones taste like sunshine.",
            "Planted garlic cloves in the raised bed before the first frost.",
            "Slugs destroyed half the lettuce seedlings overnight. War has been declared.",
            "Compost heap is steaming in the cold morning air. Strangely satisfying.",
            "Sowed sweet peas indoors on the windowsill; the kitchen smells of damp soil.",
            "Mrs. Okafor from plot 14 gave me rhubarb crowns and a lecture about mulching.",
            "Harvested the first courgettes. We are going to be drowning in them by August.",
            "Pruned the apple tree with the borrowed loppers and hoped for the best.",
        ],
        "lists": [["garlic", "broad beans", "onion sets", "sweet peas"],
                  ["weed the beds", "fix the water butt", "net the brassicas"]],
    },
    "dog": {
        "headings": ["Biscuit", "Dog walk"],
        "sentences": [
            "Biscuit rolled in something unspeakable at the park and needed a bath immediately.",
            "Took Biscuit to the beach; she chased gulls with total commitment and zero success.",
            "The vet says Biscuit is a little overweight. No more cheese from the table.",
            "Biscuit learned to ring the bell by the door when she wants to go out. Genius dog.",
            "Long walk with Biscuit through the beech woods, leaves crunching underfoot.",
            "Biscuit was sick in the night; sat up with her on the kitchen floor until three.",
            "Biscuit's birthday — she got a squeaky hedgehog and destroyed it in four minutes.",
        ],
        "lists": [["dog food", "poo bags", "flea treatment"]],
    },
    "work": {
        "headings": ["Work", "Project Lighthouse", "At the office"],
        "sentences": [
            "Project Lighthouse deadline moved again. The migration scripts still fail on the staging database.",
            "Long design review about the Lighthouse sync engine; we finally agreed to drop the custom cache.",
            "Spent the whole day chasing a race condition in the queue consumer. Found it at 5:45 pm.",
            "One-to-one with Priya. She thinks I should lead the reliability workstream next quarter.",
            "The deploy went smoothly for once. Celebrated with terrible office coffee.",
            "Too many meetings, not enough deep work. Blocked out Thursday mornings for focus time.",
            "Wrote the postmortem for Tuesday's outage; the root cause was an expired certificate.",
            "Pair-programmed with Jonas on the parser rewrite. He types alarmingly fast.",
            "Quarterly planning: Lighthouse phase two is mostly about offline support and conflict resolution.",
        ],
        "code": [
            ("python", "def retry(fn, attempts=3):\n    for i in range(attempts):\n        try:\n            return fn()\n        except TimeoutError:\n            continue\n    raise RuntimeError('gave up')"),
            ("sql", "SELECT queue, count(*)\nFROM jobs\nWHERE state = 'stuck'\nGROUP BY queue;"),
            ("rust", "fn backoff(attempt: u32) -> Duration {\n    Duration::from_millis(100 * 2u64.pow(attempt))\n}"),
            ("sh", "kubectl rollout status deploy/lighthouse-sync --timeout=120s"),
        ],
        "lists": [["fix flaky sync test", "review Jonas's PR", "write postmortem"],
                  ["Lighthouse: offline mode", "Lighthouse: conflict resolution", "metrics dashboard"]],
    },
    "language": {
        "headings": ["Português", "Language practice"],
        "sentences": [
            "Portuguese lesson with Inês: the subjunctive is still a mystery wrapped in an enigma.",
            "Watched a film in Portuguese without subtitles and understood maybe forty percent.",
            "Practised verb conjugations on the train. Eu sou, tu és, ele é… and then my stop.",
            "Learned the word saudade properly today, and it hit harder than expected.",
            "Ordered a galão and a pastel de nata entirely in Portuguese at the café. Small victory.",
            "Vocabulary flashcards: 30 new words, mostly about the kitchen and the weather.",
        ],
        "quotes": ["Devagar se vai ao longe.", "Quem não arrisca não petisca."],
    },
    "baking": {
        "headings": ["Bread", "Baking", "Kitchen experiments"],
        "sentences": [
            "Fed the sourdough starter (her name is Doughlores) and she doubled in four hours.",
            "The sourdough loaf came out flat and dense again. Maybe the kitchen is too cold.",
            "Finally a proper ear on the sourdough! Open crumb, crackling crust. Took a photo.",
            "Baked cinnamon buns for the neighbours; the whole street smelled of cardamom.",
            "Tried a rye loaf with caraway seeds. Dense, earthy, excellent with butter.",
            "Made focaccia with rosemary from the garden and far too much olive oil.",
        ],
        "lists": [["500 g strong white flour", "350 g water", "100 g starter", "10 g salt"],
                  ["autolyse 1 h", "stretch and fold × 4", "cold retard overnight"]],
    },
    "family": {
        "headings": ["Family", "Mara", "Sunday lunch"],
        "sentences": [
            "Called Mara for an hour; she is thinking about leaving the orchestra and moving north.",
            "Sunday lunch at Mum's. Dad told the story about the caravan and the goat again.",
            "Mara's twins turned five. Chaos, cake and an alarming amount of glitter.",
            "Dad's hip operation went well. He is already complaining about the hospital food.",
            "Helped Mum sort through Grandma's letters. Found a photograph from 1962 in Porto.",
            "Long video call with Mara about Dad's birthday plans. We disagree about everything.",
        ],
    },
    "travel": {
        "headings": ["Travel", "On the road", "Journey notes"],
        "sentences": [
            "Arrived in Lisbon late; the tram up the hill was packed, but the view was worth it.",
            "Kyoto in the early morning: empty temples, wet stone paths, the smell of incense.",
            "Missed the connecting train in Lyon and spent four unexpected hours in a café.",
            "Hiking in Patagonia — wind so strong it nearly took my hat and my dignity.",
            "Packed for the trip far too late at night. Forgot the phone charger, obviously.",
            "Back home after two weeks away. The house smells of dust and Biscuit is ecstatic.",
            "Walked along the Douro at sunset; the bridges glowed and the city felt ancient.",
        ],
    },
    "reading": {
        "headings": ["Reading", "Books"],
        "sentences": [
            "Finished 'The Cartographer's Daughter'. The last chapter left me staring at the wall.",
            "Started 'Salt and Iron', a long novel about a fishing village. Slow but beautiful.",
            "Book club argued for two hours about whether the narrator of 'Glass Orchards' was reliable.",
            "Reading poetry before bed again; it helps more than scrolling ever did.",
            "Abandoned 'The Quantum Gardener' at page 90. Life is too short.",
        ],
        "quotes": ["We read to know we are not alone.", "Every map is a kind of autobiography."],
    },
    "sleep": {
        "headings": ["Sleep", "Rough night"],
        "sentences": [
            "Couldn't sleep again; lay awake from 3 am listening to the rain on the skylight.",
            "Tried the no-screens-after-ten rule. Slept eight hours for the first time in weeks.",
            "Woke up exhausted despite going to bed early. Strange, vivid dreams about trains.",
            "Insomnia is back. Read in the kitchen with chamomile tea until the birds started.",
            "Afternoon nap on the sofa with Biscuit. Felt human again afterwards.",
        ],
    },
    "music": {
        "headings": ["Piano", "Practice"],
        "sentences": [
            "Piano practice: the left hand in the Satie piece is finally behaving.",
            "Forty minutes of scales. Boring, but the fingers are getting faster.",
            "Played the old upright at Mum's house; it is badly out of tune and I love it.",
            "Lesson with Mr. Haldane. He says I rush the quiet passages because I'm nervous.",
            "Recorded myself playing the nocturne and cringed at every wrong note.",
        ],
    },
    "home": {
        "headings": ["The house", "Moving", "DIY"],
        "sentences": [
            "Viewed a terraced house on Elm Row. Damp in the cellar, but the garden is lovely.",
            "Moving boxes everywhere. Biscuit is deeply suspicious of the whole operation.",
            "Painted the spare room a colour the tin called 'Quiet Fog'. It is just grey.",
            "The boiler broke in the middle of a cold snap. Engineer can't come until Friday.",
            "Put up shelves in the study. Only two extra holes in the wall. Progress.",
        ],
    },
}

WEATHER = [
    "Grey and drizzly all day.", "Bright, cold sunshine.", "Thunderstorm in the evening.",
    "First snow of the winter — only a dusting.", "Hot and humid; the city felt sticky.",
    "Fog rolling in from the estuary.", "Wind howling around the chimney.",
    "Blue sky, crisp air, perfect walking weather.", "Rain, rain and more rain. 🌧️",
]

MOOD_OPENERS = [
    "Quiet day.", "Busy, busy day.", "Not much to report.", "A good day, on balance.",
    "Strange day.", "Felt restless all morning.", "Productive and tired.",
    "Slow start, better finish.", "Grateful for small things today.",
]

FILLER = [
    "Cooked lentil soup and listened to an old radio drama.",
    "Tidied the desk, which immediately made everything feel more possible.",
    "Met Sanne for coffee at the café on Rua Nova; we talked for two hours.",
    "Paid the bills and finally replied to the pile of emails.",
    "Watched the sunset from the bench by the harbour.",
    "Made a list of things I keep putting off. It was a long list.",
    "Called the bank. Twenty-five minutes of hold music.",
    "Wrote three pages of morning pages before anything else.",
    "Fixed the wobbly kitchen chair with glue and optimism.",
    "Thinking about what I want the next year to look like.",
    "Bought flowers for no reason. Ranunculus, orange and pink.",
    "Café au lait, croissant, and the crossword — a naïve attempt at a slow morning.",
]

UNICODE_BITS = ["café", "naïve", "façade", "Zürich", "smörgåsbord", "東京", "–", "—", "…", "✓", "☕", "🌱", "🐕", "Ωmega", "π ≈ 3.14159"]


def theme_mix(rng: random.Random, day: dt.date) -> list[str]:
    """Pick themes for a day, with seasonality and life 'eras' so topics drift over years."""
    weights = {name: 1.0 for name in THEMES}
    m = day.month
    weights["garden"] *= 3.0 if m in (3, 4, 5, 6, 7, 8, 9) else 0.3
    weights["running"] *= 1.8 if day.year % 3 != 0 else 0.6
    weights["language"] *= 2.5 if day.year in (2019, 2020, 2023, 2024) else 0.4
    weights["home"] *= 3.0 if (day.year in (2021, 2025) and m in (2, 3, 4, 5)) else 0.3
    weights["travel"] *= 3.0 if m in (7, 8, 10) else 0.5
    weights["work"] *= 0.3 if day.weekday() >= 5 else 2.0
    weights["baking"] *= 2.0 if day.year >= 2020 else 0.4
    weights["sleep"] *= 1.5 if m in (11, 12, 1, 2) else 0.7
    names = list(weights)
    k = rng.choice([1, 1, 2, 2, 2, 3])
    chosen: list[str] = []
    while len(chosen) < k:
        pick = rng.choices(names, weights=[weights[n] for n in names])[0]
        if pick not in chosen:
            chosen.append(pick)
    return chosen


def fmt(s: str, rng: random.Random) -> str:
    return s.replace("{n}", str(rng.randint(3, 21)))


def paragraph(rng: random.Random, theme: str, sentences: int) -> str:
    bank = THEMES[theme]["sentences"]
    out = [fmt(x, rng) for x in rng.sample(bank, min(sentences, len(bank)))]
    if rng.random() < 0.4:
        out.insert(rng.randint(0, len(out)), rng.choice(FILLER))
    if rng.random() < 0.08:
        out.append(f"(Note to self: {rng.choice(UNICODE_BITS)}.)")
    return " ".join(out)


def make_entry(rng: random.Random, day: dt.date) -> str:
    roll = rng.random()
    if roll < 0.012:
        return ""  # an empty entry: opened, saved, nothing written
    if roll < 0.02:
        return "\n\n"  # whitespace-only
    size = rng.choices(["tiny", "short", "medium", "long", "epic"], weights=[10, 30, 35, 20, 5])[0]
    themes = theme_mix(rng, day)
    parts: list[str] = []

    if size == "tiny":
        return f"{rng.choice(MOOD_OPENERS)} {rng.choice(WEATHER)}\n"

    if rng.random() < 0.6:
        parts.append(f"# {day.strftime('%A')} {day.day} {day.strftime('%B %Y')}")
    parts.append(f"{rng.choice(MOOD_OPENERS)} {rng.choice(WEATHER)}")

    n_paragraphs = {"short": 1, "medium": rng.randint(2, 4), "long": rng.randint(4, 7), "epic": rng.randint(8, 14)}[size]
    for i in range(n_paragraphs):
        theme = themes[i % len(themes)]
        spec = THEMES[theme]
        if size != "short" and rng.random() < 0.35:
            parts.append(f"## {rng.choice(spec['headings'])}")
        parts.append(paragraph(rng, theme, rng.randint(2, 5) if size != "short" else rng.randint(1, 3)))
        r = rng.random()
        if r < 0.15 and spec.get("lists"):
            items = rng.choice(spec["lists"])
            if rng.random() < 0.5:
                parts.append("\n".join(f"- {it}" for it in items))
            else:
                parts.append("\n".join(f"{j + 1}. {it}" for j, it in enumerate(items)))
        elif r < 0.25 and spec.get("quotes"):
            parts.append("> " + rng.choice(spec["quotes"]))
        elif r < 0.33 and spec.get("code"):
            lang, code = rng.choice(spec["code"])
            parts.append(f"```{lang}\n{code}\n```")
        elif r < 0.37:
            parts.append(f"- [x] {rng.choice(FILLER)}\n- [ ] {rng.choice(FILLER)}")

    if day.month == 12 and day.day == 31:
        parts.append("## Looking back on the year\n\nAnother year done. " + paragraph(rng, themes[0], 3))
    if day.month == 1 and day.day == 1:
        parts.append("## Intentions for the new year\n\n- write more often\n- run the half marathon\n- be kinder to myself")
    if day.month == 2 and day.day == 29:
        parts.append("A leap day! An extra day that doesn't quite count. 🐸")

    rng.random()  # formerly the bookmark roll; kept so existing seeds give the same entries
    return "\n\n".join(parts) + "\n"


def daterange(start: dt.date, end: dt.date):
    d = start
    while d <= end:
        yield d
        d += dt.timedelta(days=1)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out", help="output directory (created if missing; existing files are never overwritten)")
    ap.add_argument("--start", default="2016-12-01")
    ap.add_argument("--end", default="2026-11-29")
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--noise", action="store_true", help="also write distractor files for import tests")
    args = ap.parse_args()

    rng = random.Random(args.seed)
    start = dt.date.fromisoformat(args.start)
    end = dt.date.fromisoformat(args.end)
    os.makedirs(args.out, exist_ok=True)

    # Two-state Markov chain: periods of consistent daily writing and gaps.
    writing = True
    written = skipped = 0
    for day in daterange(start, end):
        forced = (day.month, day.day) in ((1, 1), (12, 31), (2, 29), (2, 28), (3, 1))
        if writing and rng.random() < 0.04:
            writing = False
        elif not writing and rng.random() < 0.25:
            writing = True
        if not (writing or forced) or (writing and not forced and rng.random() < 0.12):
            skipped += 1
            continue
        path = os.path.join(args.out, f"{day.isoformat()}.md")
        if os.path.exists(path):
            continue
        with open(path, "w", encoding="utf-8", newline="\n") as f:
            f.write(make_entry(rng, day))
        written += 1

    if args.noise:
        noise = {
            "unrelated.txt": "not a diary entry\n",
            "notes.md": "# random notes\n",
            "2023-02-30.md": "invalid calendar date\n",
            "2023-13-01.md": "invalid month\n",
            "2024-1-05.md": "wrong digit count\n",
            "2024-01-05.markdown": "wrong extension\n",
        }
        for name, content in noise.items():
            p = os.path.join(args.out, name)
            if not os.path.exists(p):
                with open(p, "w", encoding="utf-8") as f:
                    f.write(content)
        sub = os.path.join(args.out, "nested")
        os.makedirs(sub, exist_ok=True)
        p = os.path.join(sub, "2024-03-03.md")
        if not os.path.exists(p):
            with open(p, "w", encoding="utf-8") as f:
                f.write("nested files are ignored by the non-recursive importer\n")
        with open(os.path.join(args.out, "2024-04-04.md"), "wb") as f:
            f.write(b"invalid utf-8: \xff\xfe\n")

    print(f"wrote {written} entries ({skipped} days skipped) to {args.out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
