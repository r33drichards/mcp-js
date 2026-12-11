---------------------------- MODULE FsLabelAtomicWrite ----------------------------
EXTENDS Naturals

CONSTANTS Mode,
          MaxMoves

VARIABLES head,
          reflog,
          phase,
          pending,
          moves

vars == <<head, reflog, phase, pending, moves>>

Vals == 1..MaxMoves

TypeOK ==
    /\ head    \in 0..MaxMoves
    /\ reflog  \subseteq Vals
    /\ phase   \in {"idle", "reflogPending"}
    /\ pending \in 0..MaxMoves
    /\ moves   \in 0..MaxMoves

Init ==
    /\ head    = 0
    /\ reflog  = {}
    /\ phase   = "idle"
    /\ pending = 0
    /\ moves   = 0

StartMove ==
    /\ phase = "idle"
    /\ moves < MaxMoves
    /\ moves' = moves + 1
    /\ LET v == moves + 1 IN
         IF Mode = "combined"
           THEN /\ head'    = v
                /\ reflog'  = reflog \cup {v}
                /\ phase'   = "idle"
                /\ pending' = 0
           ELSE /\ head'    = v
                /\ reflog'  = reflog
                /\ phase'   = "reflogPending"
                /\ pending' = v

CompleteReflog ==
    /\ Mode = "split"
    /\ phase = "reflogPending"
    /\ reflog'  = reflog \cup {pending}
    /\ phase'   = "idle"
    /\ pending' = 0
    /\ UNCHANGED <<head, moves>>

FailReflog ==
    /\ Mode = "split"
    /\ phase = "reflogPending"
    /\ phase'   = "idle"
    /\ pending' = 0
    /\ UNCHANGED <<head, reflog, moves>>

Next ==
    \/ StartMove
    \/ CompleteReflog
    \/ FailReflog

Spec == Init /\ [][Next]_vars

StableReflogCoversHead == (phase = "idle") => ((head = 0) \/ (head \in reflog))

AlwaysReflogCoversHead == (head = 0) \/ (head \in reflog)
===============================================================================
