import Std

/-!
# Progress of a Forgejo issue workflow

One initial request, after planning. Issues are vertices of a fixed finite DAG.
A tick changes one issue or leaves the snapshot unchanged. Only agent turns
occupy worker slots. See README.md for scope and assumptions.
-/

namespace ForgeBot

inductive Task where
  | verify                         -- direct delivery or integrated acceptance
  | implement (fixes : Nat)        -- upper bound on further rounds of findings

structure Plan (n : Nat) where
  root : Fin n
  task : Fin n → Task
  needs : Fin n → Fin n → Prop
  covers : ∀ i, i ≠ root → Relation.TransGen needs root i
  acyclic : WellFounded (fun j i => needs i j)
  workers : Nat
  positive : 0 < workers

inductive Job where
  | work (task : Task)
  | review (fixes : Nat)

inductive Phase where
  | waiting                        -- undispatched task or sleeping coordinator
  | queued (job : Job)
  | running (job : Job)
  | approved                       -- current head approved, still awaiting merge
  | merged                         -- that exact head merged, closure outstanding
  | closed                         -- verified issue closure

/-- A handoff ends the current turn, including on findings. Only a fresh
review can approve a revised implementation. -/
inductive Move (task : Task) : Phase → Phase → Prop where
  | dispatch : Move task .waiting (.queued (.work task))
  | start : Move task (.queued job) (.running job)
  | deliver : Move task (.running (.work .verify)) .closed
  | submit : Move task (.running (.work (.implement k))) (.queued (.review k))
  | findings : Move task (.running (.review (k + 1))) (.queued (.work (.implement k)))
  | approve : Move task (.running (.review k)) .approved
  | merge : Move task .approved .merged
  | close : Move task .merged .closed

abbrev State (n : Nat) := Fin n → Phase

variable {n : Nat} {w : Plan n} {s s' : State n}

def Ready (w : Plan n) (s : State n) (i : Fin n) : Prop :=
  ∀ j, w.needs i j → s j = .closed

def Phase.busy : Phase → Bool
  | .running _ => true
  | _ => false

def Idle (s : State n) : Prop := ∀ i, (s i).busy = false

def Eligible (w : Plan n) (s : State n) (i : Fin n) : Prop :=
  match s i with
  | .waiting => Ready w s i
  | .queued _ => ((List.finRange n).filter fun j => (s j).busy).length < w.workers
  | _ => True

def update (s : State n) (i : Fin n) (p : Phase) : State n :=
  fun j => if j = i then p else s j

def Step (w : Plan n) (s s' : State n) : Prop :=
  ∃ i p, Eligible w s i ∧ Move (w.task i) (s i) p ∧ s' = update s i p

def Enabled (w : Plan n) (s : State n) : Prop := ∃ s', Step w s s'

def AllClosed (s : State n) : Prop := ∀ i, s i = .closed

/-- A permanently blocked external operation can stutter indefinitely in a
run. Fairness below is a separate assumption for the liveness theorems. -/
structure Run (w : Plan n) where
  atTime : Nat → State n
  initial : ∀ i, atTime 0 i = .waiting
  tick : ∀ t, atTime (t + 1) = atTime t ∨ Step w (atTime t) (atTime (t + 1))

/-- Some enabled action eventually occurs. There is no per-issue scheduling
order, delay bound or assumption that a particular agent gets served. -/
def Fair (r : Run w) : Prop :=
  ∀ t, Enabled w (r.atTime t) → ∃ u ≥ t, Step w (r.atTime u) (r.atTime (u + 1))

/-- The scheduling assumption is satisfiable for every plan. Choose any
successor when possible and keep the last snapshot once no step exists. -/
theorem fairRunExists (w : Plan n) : ∃ r : Run w, Fair r := by
  classical
  let next (s : State n) := if h : Enabled w s then h.choose else s
  let trace : Nat → State n := Nat.rec (fun _ => .waiting) (fun _ => next)
  have advances (t : Nat) (h : Enabled w (trace t)) : Step w (trace t) (trace (t + 1)) := by
    change Step w (trace t) (next (trace t))
    simpa [next, h] using h.choose_spec
  have tick (t : Nat) : trace (t + 1) = trace t ∨ Step w (trace t) (trace (t + 1)) := by
    by_cases h : Enabled w (trace t)
    · exact .inr (advances t h)
    · exact .inl (show next (trace t) = trace t by simp [next, h])
  exact ⟨⟨trace, fun _ => rfl, tick⟩, fun t h => ⟨t, Nat.le_refl _, advances t h⟩⟩

/-! ## No deadlocked open graph -/

private theorem canMove (task : Task) (p : Phase) (h : p ≠ .closed) :
    ∃ q, Move task p q := by
  cases p with
  | waiting => exact ⟨_, .dispatch⟩
  | queued => exact ⟨_, .start⟩
  | running job =>
    cases job with
    | review => exact ⟨_, .approve⟩
    | work t =>
      cases t with
      | verify => exact ⟨_, .deliver⟩
      | implement => exact ⟨_, .submit⟩
  | approved => exact ⟨_, .merge⟩
  | merged => exact ⟨_, .close⟩
  | closed => contradiction

/-- With no possible step, no issue can be left waiting on another.
A running job can release a slot even when the pool is full. -/
theorem noPendingAtRest (halt : ¬ Enabled w s) : AllClosed s := by
  have stuck (i : Fin n) (eligible : Eligible w s i) : s i = .closed := by
    apply Classical.byContradiction
    intro openIssue
    obtain ⟨p, move⟩ := canMove (w.task i) _ openIssue
    exact halt ⟨_, i, p, eligible, move, rfl⟩
  have idle : Idle s := by
    intro i
    cases h : s i <;> try rfl
    have := stuck i (by simp [Eligible, h])
    simp [h] at this
  have empty : (List.finRange n).filter (fun i => (s i).busy) = [] :=
    List.filter_eq_nil_iff.mpr fun i _ => by simp [idle i]
  intro i
  induction i using w.acyclic.induction with
  | h i ih =>
    apply stuck
    unfold Eligible
    split
    · exact ih
    · simpa [empty] using w.positive
    · trivial

/-! ## A finite budget of state changes -/

/-- Starting a queued job and ending its turn each cost one step.
A findings round adds four (start work, submit, start review, decide). -/
private def Job.remaining : Job → Nat
  | .work .verify => 1
  | .work (.implement k) => 4 * k + 5
  | .review k => 4 * k + 3

private def Phase.remaining (task : Task) : Phase → Nat
  | .waiting => (Job.work task).remaining + 2
  | .queued job => job.remaining + 1
  | .running job => job.remaining
  | .approved => 2
  | .merged => 1
  | .closed => 0

private theorem Move.decreases {task : Task} {p q : Phase} (h : Move task p q) :
    q.remaining task < p.remaining task := by
  cases h <;> simp [Phase.remaining, Job.remaining] <;> omega

def remaining (w : Plan n) (s : State n) : Nat :=
  ((List.finRange n).map fun i => (s i).remaining (w.task i)).sum

private theorem sumDecreases {f g : Fin n → Nat} (le : ∀ i, f i ≤ g i)
    {i : Fin n} (lt : f i < g i) :
    ((List.finRange n).map f).sum < ((List.finRange n).map g).sum := by
  have aux (l : List (Fin n)) :
      (l.map f).sum ≤ (l.map g).sum ∧
      (i ∈ l → (l.map f).sum < (l.map g).sum) := by
    induction l with
    | nil => simp
    | cons j l ih =>
      simp only [List.map_cons, List.sum_cons, List.mem_cons]
      refine ⟨Nat.add_le_add (le j) ih.1, ?_⟩
      rintro (rfl | mem)
      · exact Nat.add_lt_add_of_lt_of_le lt ih.1
      · exact Nat.add_lt_add_of_le_of_lt (le j) (ih.2 mem)
  exact (aux _).2 (List.mem_finRange i)

theorem Step.decreases (h : Step w s s') : remaining w s' < remaining w s := by
  obtain ⟨i, p, _, move, rfl⟩ := h
  unfold remaining
  apply sumDecreases (i := i)
  · intro j
    by_cases e : j = i
    · subst j
      simpa [update] using Nat.le_of_lt move.decreases
    · simp [update, e]
  · simpa [update] using move.decreases

variable {r : Run w}

private theorem Run.nonincreasing (r : Run w) {t u : Nat} (le : t ≤ u) :
    remaining w (r.atTime u) ≤ remaining w (r.atTime t) := by
  induction le with
  | refl => exact Nat.le_refl _
  | @step u _ ih =>
    rcases r.tick u with same | step
    · rwa [same]
    · exact Nat.le_trans (Nat.le_of_lt step.decreases) ih

/-- Every fair schedule drains, from any time, even with just one worker. -/
theorem eventuallyClosed (fair : Fair r) (t : Nat) :
    ∃ u ≥ t, AllClosed (r.atTime u) := by
  induction t using (measure (fun k => remaining w (r.atTime k))).wf.induction with
  | h t ih =>
    by_cases enabled : Enabled w (r.atTime t)
    · obtain ⟨u, le, step⟩ := fair t enabled
      have lt := Nat.lt_of_lt_of_le step.decreases (r.nonincreasing le)
      obtain ⟨v, later, done⟩ := ih (u + 1) lt
      exact ⟨v, Nat.le_trans (Nat.le.step le) later, done⟩
    · exact ⟨t, Nat.le_refl _, noPendingAtRest enabled⟩

/-! ## Individual turns, exit and acceptance -/

private theorem Run.localTick (r : Run w) (t : Nat) (i : Fin n) :
    r.atTime (t + 1) i = r.atTime t i ∨
    (Eligible w (r.atTime t) i ∧ Move (w.task i) (r.atTime t i) (r.atTime (t + 1) i)) := by
  rcases r.tick t with same | ⟨j, p, eligible, move, next⟩
  · exact .inl (by rw [same])
  rw [next]
  by_cases e : i = j
  · subst j
    exact .inr ⟨eligible, by simpa [update] using move⟩
  · exact .inl (by simp [update, e])

variable {t u : Nat} {i : Fin n} {job : Job}

/-- Even a particular issue cannot starve. Its current phase eventually
takes a real transition, possibly after other issues have made progress. -/
theorem noAgentBlockedForever (fair : Fair r) (pending : r.atTime t i ≠ .closed) :
    ∃ u ≥ t, r.atTime u i = r.atTime t i ∧
      Move (w.task i) (r.atTime t i) (r.atTime (u + 1) i) := by
  apply Classical.byContradiction
  intro blocked
  have stuck (v : Nat) (le : t ≤ v) : r.atTime v i = r.atTime t i := by
    induction le with
    | refl => rfl
    | @step v le ih =>
      rcases r.localTick v i with same | ⟨_, move⟩
      · exact same.trans ih
      · rw [ih] at move
        exact False.elim (blocked ⟨v, le, ih, move⟩)
  obtain ⟨v, le, done⟩ := eventuallyClosed fair t
  exact pending ((stuck v le).symm.trans (done i))

theorem queuedStarts (fair : Fair r) (queued : r.atTime t i = .queued job) :
    ∃ u > t, r.atTime u i = .running job := by
  obtain ⟨u, le, _, move⟩ := noAgentBlockedForever fair (by rw [queued]; simp)
  rw [queued] at move
  refine ⟨u + 1, Nat.succ_le_succ le, ?_⟩
  generalize r.atTime (u + 1) i = q at move ⊢
  cases move
  rfl

theorem runningExits (fair : Fair r) (running : r.atTime t i = .running job) :
    ∃ u > t, (r.atTime u i).busy = false := by
  obtain ⟨u, le, _, move⟩ := noAgentBlockedForever fair (by rw [running]; simp)
  rw [running] at move
  refine ⟨u + 1, Nat.succ_le_succ le, ?_⟩
  generalize r.atTime (u + 1) i = q at move ⊢
  cases move <;> rfl

theorem Run.staysClosed (r : Run w) (le : t ≤ u) (done : r.atTime t i = .closed) :
    r.atTime u i = .closed := by
  induction le with
  | refl => exact done
  | @step v _ ih =>
    rcases r.localTick v i with same | ⟨_, move⟩
    · exact same.trans ih
    · rw [ih] at move
      cases move

/-- Dispatch is the only way out of waiting. Verified prerequisites
therefore hold through execution, review and closure, even without fairness. -/
theorem Run.prerequisites (r : Run w) (started : r.atTime t i ≠ .waiting) :
    Ready w (r.atTime t) i := by
  induction t with
  | zero => exact False.elim (started (r.initial i))
  | succ t ih =>
    have ready : Ready w (r.atTime t) i := by
      by_cases waiting : r.atTime t i = .waiting
      · rcases r.localTick t i with same | ⟨eligible, _⟩
        · exact False.elim (started (same.trans waiting))
        · simpa [Eligible, waiting] using eligible
      · exact ih waiting
    exact fun j dep => r.staysClosed (Nat.le_succ t) (ready j dep)

/-- Closure of a direct prerequisite implies closure along its entire path. -/
theorem Run.pathClosed (r : Run w) (started : r.atTime t i ≠ .waiting)
    {j : Fin n} (path : Relation.TransGen w.needs i j) : r.atTime t j = .closed := by
  induction path with
  | single edge => exact r.prerequisites started _ edge
  | tail _ edge ih => exact r.prerequisites (by simp [ih]) _ edge

/-- The initial call cannot finish early, even with only direct links to
final outcomes. -/
theorem rootClosedIff (r : Run w) (t : Nat) :
    r.atTime t w.root = .closed ↔ AllClosed (r.atTime t) := by
  constructor
  · intro done j
    by_cases e : j = w.root
    · rwa [e]
    · exact r.pathClosed (by simp [done]) (w.covers j e)
  · exact fun all => all w.root

/-- Once all agents have exited for good, the only possible outstanding
work is an approved PR awaiting merge or its issue awaiting closure. -/
theorem afterLastExit (fair : Fair r) (exited : ∀ u ≥ t, Idle (r.atTime u)) (i : Fin n) :
    r.atTime t i = .closed ∨ r.atTime t i = .approved ∨ r.atTime t i = .merged := by
  have noQueue (u : Nat) (le : t ≤ u) (j : Job) (queued : r.atTime u i = .queued j) :
      False := by
    obtain ⟨v, later, runs⟩ := queuedStarts fair queued
    have idle := exited v (Nat.le_trans le (Nat.le_of_lt later)) i
    simp [runs, Phase.busy] at idle
  cases phase : r.atTime t i with
  | waiting =>
    obtain ⟨u, le, _, move⟩ := noAgentBlockedForever fair (by rw [phase]; simp)
    rw [phase] at move
    apply False.elim
    apply noQueue (u + 1) (Nat.le.step le) (.work (w.task i))
    generalize r.atTime (u + 1) i = q at move ⊢
    cases move
    rfl
  | queued j => exact False.elim (noQueue t (Nat.le_refl _) j phase)
  | running =>
    have idle := exited t (Nat.le_refl _) i
    simp [phase, Phase.busy] at idle
  | approved | merged | closed => simp

/-- Only the root could be awaiting a merge or closure at the last exit.
It could not even have started with a pending child. -/
theorem childrenClosedAfterExit (fair : Fair r) (exited : ∀ u ≥ t, Idle (r.atTime u))
    (child : i ≠ w.root) : r.atTime t i = .closed := by
  apply r.pathClosed _ (w.covers i child)
  rcases afterLastExit fair exited w.root with h | h | h <;> simp [h]

theorem noPendingAfterExit (fair : Fair r) (exited : ∀ u ≥ t, Idle (r.atTime u))
    (noMergeDue : r.atTime t w.root ≠ .approved)
    (noCloseDue : r.atTime t w.root ≠ .merged) : AllClosed (r.atTime t) := by
  apply (rootClosedIff r t).mp
  exact (afterLastExit fair exited w.root).resolve_right (by simp [noMergeDue, noCloseDue])

private def Phase.direct : Phase → Prop
  | .waiting | .closed => True
  | .queued j | .running j => j = .work .verify
  | _ => False

private theorem Run.direct (r : Run w) (verify : w.task i = .verify) (t : Nat) :
    (r.atTime t i).direct := by
  induction t with
  | zero => simp [r.initial, Phase.direct]
  | succ t ih =>
    rcases r.localTick t i with same | ⟨_, move⟩
    · rwa [same]
    rw [verify] at move
    generalize r.atTime t i = p at move ih
    generalize r.atTime (t + 1) i = q at move ⊢
    cases move <;> simp_all [Phase.direct]

/-- A separate coordination issue has an acceptance turn, no PR of its own.
Here agent exit alone suffices, including for plans with reviewed children. -/
theorem noPendingAfterCoordinatorExit (fair : Fair r) (exited : ∀ u ≥ t, Idle (r.atTime u))
    (acceptance : w.task w.root = .verify) : AllClosed (r.atTime t) := by
  have direct := r.direct acceptance t
  apply noPendingAfterExit fair exited <;> intro h <;> simp [h, Phase.direct] at direct

theorem initialCallFinishes (fair : Fair r) :
    ∃ t, ∀ u ≥ t, r.atTime u w.root = .closed := by
  obtain ⟨t, _, done⟩ := eventuallyClosed fair 0
  exact ⟨t, fun _ le => r.staysClosed le (done w.root)⟩

/-! ## Why the merge proviso matters

A one-worker, one-issue fair run. After review at tick 5 no agent runs again,
yet the approved PR still has to merge and the issue still has to close.
-/
namespace Example

def plan : Plan 1 where
  root := 0
  task := fun _ => .implement 0
  needs := fun _ _ => False
  covers := fun i ne => False.elim (ne (Subsingleton.elim i 0))
  acyclic := ⟨fun i => .intro i (fun _ dep => False.elim dep)⟩
  workers := 1
  positive := by decide

def phase : Nat → Phase
  | 0 => .waiting
  | 1 => .queued (.work (.implement 0))
  | 2 => .running (.work (.implement 0))
  | 3 => .queued (.review 0)
  | 4 => .running (.review 0)
  | 5 => .approved
  | 6 => .merged
  | _ + 7 => .closed

private theorem single {p q : Phase} (m : Move (.implement 0) p q) :
    Step plan (fun _ => p) (fun _ => q) := by
  refine ⟨0, q, ?_, m, ?_⟩
  · cases p with
    | waiting => exact fun _ dep => False.elim dep
    | queued job => exact Nat.lt_succ_self 0
    | _ => trivial
  · funext i
    simp [update, Subsingleton.elim i (0 : Fin 1)]

private theorem progresses (t : Nat) (h : t < 7) :
    Step plan (fun _ => phase t) (fun _ => phase (t + 1)) := by
  match t with
  | 0 => exact single .dispatch
  | 1 => exact single .start
  | 2 => exact single .submit
  | 3 => exact single .start
  | 4 => exact single .approve
  | 5 => exact single .merge
  | 6 => exact single .close
  | _ + 7 => omega

private theorem terminal (t : Nat) (le : 7 ≤ t) : phase t = .closed := by
  obtain ⟨k, rfl⟩ := Nat.exists_eq_add_of_le le
  rw [Nat.add_comm]
  rfl

def run : Run plan where
  atTime t _ := phase t
  initial _ := rfl
  tick t := by
    by_cases h : t < 7
    · exact .inr (progresses t h)
    · exact .inl (by rw [terminal t (by omega), terminal (t + 1) (by omega)])

theorem exitBeforeClosure : Fair run ∧ (∀ u ≥ 5, Idle (run.atTime u)) ∧
    ¬ AllClosed (run.atTime 5) ∧ AllClosed (run.atTime 7) := by
  refine ⟨?_, ?_, fun done => ?_, fun _ => rfl⟩
  · intro t enabled
    by_cases h : t < 7
    · exact ⟨t, Nat.le_refl _, progresses t h⟩
    · obtain ⟨_, i, p, _, move, _⟩ := enabled
      change Move _ (phase t) p at move
      rw [terminal t (by omega)] at move
      cases move
  · intro u le i
    obtain ⟨k, rfl⟩ := Nat.exists_eq_add_of_le le
    rw [Nat.add_comm]
    match k with
    | 0 | 1 | _ + 2 => rfl
  · have : Phase.approved = .closed := done 0
    contradiction

end Example
end ForgeBot
