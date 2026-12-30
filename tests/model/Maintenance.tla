--------------------------- MODULE Maintenance ---------------------------
EXTENDS Naturals

\* One source page per ordered key. A move copies the value to a separate
\* destination, deletes the source and records the cursor in one commit.
\* A snapshot ID is the last examined key at that commit. Multiple references
\* to the same ID are represented by a single pin until the last release.
CONSTANTS N, Limit
Keys == 1..N
VARIABLES keep, pos, staged, source, destination, pins, released, layout, length, trimming
vars == <<keep, pos, staged, source, destination, pins, released, layout, length, trimming>>
Idle == staged = pos /\ ~trimming
Protected == {k \in Keys : \E t \in pins : k > t}

Init == /\ keep \in SUBSET Keys
        /\ pos = 0 /\ staged = 0
        /\ source = Keys /\ destination = {}
        /\ pins = {} /\ released = {}
        /\ layout = N /\ length = N /\ trimming = FALSE

Pin == /\ ~trimming
       /\ pins' = pins \cup {pos}
       /\ UNCHANGED <<keep, pos, staged, source, destination, released, layout, length, trimming>>

Unpin == /\ \E t \in pins : pins' = pins \ {t}
         /\ UNCHANGED <<keep, pos, staged, source, destination, released, layout, length, trimming>>

Prepare == /\ Idle /\ pos < N
           /\ staged' = IF pos + Limit < N THEN pos + Limit ELSE N
           /\ UNCHANGED <<keep, pos, source, destination, pins, released, layout, length, trimming>>

Publish == LET batch == ((pos + 1)..staged) \ keep IN
           /\ staged > pos
           /\ source' = source \ batch
           /\ destination' = destination \cup batch
           /\ pos' = staged
           /\ UNCHANGED <<keep, staged, pins, released, layout, length, trimming>>

\* A free entry is eligible if its retirement is no later than every pin.
Reclaim == /\ Idle
           /\ released' = {k \in destination : \A t \in pins : k <= t}
           /\ UNCHANGED <<keep, pos, staged, source, destination, pins, layout, length, trimming>>

\* Trimming publishes the layout before changing physical length. Header
\* pages and the mandatory minimum region are abstracted away.
PublishTrim == /\ Idle /\ pins = {}
               /\ layout' = CHOOSE h \in 0..layout :
                    source \subseteq 1..h /\ (h = 0 \/ h \in source)
               /\ trimming' = TRUE /\ released' = destination
               /\ UNCHANGED <<keep, pos, staged, source, destination, pins, length>>

Truncate == /\ trimming
            /\ length' = layout /\ trimming' = FALSE
            /\ UNCHANGED <<keep, pos, staged, source, destination, pins, released, layout>>

\* Retain pins conservatively across restart, as for persistent savepoints.
Crash == /\ staged' = pos /\ trimming' = FALSE
         /\ UNCHANGED <<keep, pos, source, destination, pins, released, layout, length>>

Next == Pin \/ Unpin \/ Prepare \/ Publish \/ Reclaim \/ PublishTrim \/ Truncate \/ Crash
Spec == Init /\ [][Next]_vars
Bounded == pos <= staged /\ staged <= pos + Limit /\ staged <= N
AtomicMove == /\ destination = (1..pos) \ keep
              /\ source = Keys \ destination
SafeReuse == released \subseteq destination /\ released \cap Protected = {}
SafeTrim == /\ layout <= length /\ length <= N
            /\ source \subseteq 1..layout
            /\ (Keys \ (1..layout)) \subseteq released
            /\ (trimming => pins = {})
=============================================================================
