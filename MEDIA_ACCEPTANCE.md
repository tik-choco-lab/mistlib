# Shared media API: acceptance conditions

What a media API shared by several apps, offered by mistseed or MistLib, has to pass before apps
adopt it, and where it stands. Judged on 2026-12-29 from existing records only; nothing was run for
this page.

**Current decision: not adopted.** No target below passes all three conditions, and no acceptance
run of a shared API itself is recorded.

## Conditions

| | Condition | Fails when |
| --- | --- | --- |
| A | **Muted means silent.** While a microphone is muted, anyone who joins later, and anyone after a reconnect of either side, hears nothing until it is unmuted, and then hears it | Any sound arrives while muted, or none after unmuting |
| B | **Nothing is left after leaving.** When someone leaves the room or closes the page, those who stay have no sound, audio element or connection of that person left | Any of the three remains |
| C | **After recovery, the display matches the sound.** After a lost connection or entering the room again, "active" on the speaker's page means heard and "muted" means silent, for the people already there and for those who join later | Display and sound differ in either state |

C includes each of these cases:

- the microphone capture ended and was taken again
- the microphone was switched while waiting to get back into the room
- someone joins after the microphone was unmuted

Sound is measured at the receiver. The display and the track's `enabled` do not show what is heard.

## How to judge

- Give A, B and C a result each: **pass**, **fail** or **unverified**. An overall `ok: true`, or a
  count of passed scenarios, does not replace them.
- A known defect is a **fail** of its condition, even if a test lists it separately and still
  succeeds.
- A case or environment that was not run is **unverified**. It never counts as a pass. A condition
  passes only when all of its cases do.
- **One fail or unverified is enough: the API is not adopted.**
- State with every result the commit SHA of the target, the MistLib version it loads, and whether
  the app works around a defect. Without the SHA and version, a result cannot be a pass.
- A pass that depends on an app's workaround is a pass of that app, not of the shared API.

## Results on 2026-12-29

| Target | MistLib | Workaround in the app | A | B | C |
| --- | --- | --- | --- | --- | --- |
| Shared API itself: no acceptance run recorded | none | none | Unverified | Unverified | Unverified |
| tc-vrsns with the engine replaced, commit not recorded | 0.8.0-beta.10 | No | Unverified | Unverified | **Fail** |
| tc-vrsns `270aa8afc7c1686db70ba27b22ea47fa778ac105` | 0.8.0-beta.6 | No | **Fail** | Pass | **Fail** |
| tc-vrsns `8f042f273126ad29a184e52e4cf9df3a28159bda` | 0.8.0-beta.6 | **Yes** | Unverified | Pass | Unverified |

Why, in the order of the table:

- **Shared API itself.** The media tests in this repository (last checked at `df0f55a`) cover track
  delivery, replacement and reconnects, but do not measure whether a receiver hears a muted track.
- **0.8.0-beta.10.** The mute faults of beta.6 did not appear in a trial, but its results were not
  kept, so A stays unverified. Recovery failures were also seen with this version, so C fails.
- **`270aa8a`.** A: a later connection hears the speaker while the page shows "muted". C: after
  entering again and unmuting, a later connection hears nothing while the page shows "active". The
  run reports `ok: true` and lists both under `defects`. They are fails here.
- **`8f042f2`.** The app registers its track again at each mute and enters the room again when left
  alone. With that, later joiners while muted, a capture taken again, muting while waiting, and
  joiners after unmuting all pass. A connection that is lost and recovers while muted was not
  tested, which leaves A and C unverified.

The environment behind these results is Chromium with fake microphones, stand-in relays and two
people. Real microphones, public relays, NAT traversal, three or more people, other browsers and
deployed apps are **unverified** for all three conditions, including where the table says "Pass".

Sources: mistseed's
[earlier candidate page](https://github.com/tik-choco/mistseed/blob/cea5dfe1d9d2158687d56655380253c444d2ea7a/docs/media-acceptance.md)
and its [record of `270aa8a`](https://github.com/tik-choco/mistseed/blob/cea5dfe1d9d2158687d56655380253c444d2ea7a/interop/tc-vrsns/README.md),
and the browser check that tc-vrsns keeps for `8f042f2`. That check names the Git tree of the app, which
is the one in that commit.

## Updating this page

Add a row for a new target instead of changing an old one. This page does not ask for a test run, a
CI rerun or a release; each of those is a separate decision.
