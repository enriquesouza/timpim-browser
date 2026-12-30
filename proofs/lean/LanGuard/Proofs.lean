import LanGuard.Model

/-!
# The decision of the guard is the policy, and the name rule behaves
-/

/-! ## The decision is the policy -/

namespace Rules

variable {r : Rules}

/-- The decision is exactly the policy: a navigation goes through, and anything
else goes through exactly when the origin may reach the local network. -/
theorem mayReach_eq (m : Mode) (o : Origin) :
    r.mayReach m o = (decide (m = .navigate) || r.allows o) := by
  cases m <;> cases o <;> simp [mayReach, allows]

/-- A navigation is never held back. -/
theorem navigate_is_always_allowed (o : Origin) : r.mayReach .navigate o = true :=
  by simp [mayReach_eq]

/-- A context without an origin may always connect. -/
theorem client_is_always_allowed (m : Mode) : r.mayReach m .client = true :=
  by simp [mayReach_eq, allows]

/-- Among opaque origins, only the one of a local file may connect, and it
always may. -/
theorem opaque_iff_file {m : Mode} (h : m ≠ .navigate) (file : Bool) :
    r.mayReach m (.opaque file) = file := by
  simp [mayReach_eq, allows, h]

theorem opaque_not_a_file_is_refused {m : Mode} (h : m ≠ .navigate) :
    r.mayReach m (.opaque false) = false := by
  simp [opaque_iff_file h]

theorem a_local_file_is_allowed (m : Mode) : r.mayReach m (.opaque true) = true := by
  by_cases h : m = .navigate
  · subst h; simp [mayReach_eq]
  · simp [opaque_iff_file h]

/-- A page is judged by its host. -/
theorem tuple_iff_local_host {m : Mode} (h : m ≠ .navigate) (host : Host) :
    r.mayReach m (.tuple host) = r.isLocalHost host := by
  simp [mayReach_eq, allows, h]

/-- A public page never reaches the local network. -/
theorem a_public_page_is_refused {m : Mode} (h : m ≠ .navigate) (host : Host)
    (notLocal : r.isLocalHost host = false) : r.mayReach m (.tuple host) = false := by
  simp [tuple_iff_local_host h, notLocal]

/-- A local page always reaches the local network, navigation or not. -/
theorem a_local_page_is_allowed (m : Mode) (host : Host) (isLocalHost : r.isLocalHost host = true) :
    r.mayReach m (.tuple host) = true := by
  by_cases h : m = .navigate
  · subst h; simp [mayReach_eq]
  · simp [tuple_iff_local_host h, isLocalHost]

/-- The kind of request does not matter, as long as it is not a navigation. -/
theorem the_kind_of_request_does_not_matter {m₁ m₂ : Mode} (h₁ : m₁ ≠ .navigate)
    (h₂ : m₂ ≠ .navigate) (o : Origin) : r.mayReach m₁ o = r.mayReach m₂ o := by
  simp [mayReach_eq, h₁, h₂]

/-- Whoever is refused is either an opaque origin that is not a local file's or
a page that is not local: there is no other way to be refused. -/
theorem refused_means_not_a_file_or_not_local {m : Mode} (h : m ≠ .navigate) {o : Origin}
    (refused : r.mayReach m o = false) :
    o = .opaque false ∨ ∃ host, o = .tuple host ∧ r.isLocalHost host = false := by
  cases o with
  | client => simp [client_is_always_allowed] at refused
  | «opaque» file =>
    cases file with
    | true => simp [a_local_file_is_allowed] at refused
    | false => exact Or.inl rfl
  | tuple host =>
    refine Or.inr ⟨host, rfl, ?_⟩
    simpa [tuple_iff_local_host h] using refused

/-- A navigation is never stricter than any other kind of request. -/
theorem navigation_is_never_stricter (m : Mode) (o : Origin) :
    r.mayReach m o = true → r.mayReach .navigate o = true :=
  fun _ => navigate_is_always_allowed o

/-! ## A host is judged by its name or by its address -/

theorem isLocalHost_domain (name : List UInt8) : r.isLocalHost (.domain name) = r.localName name :=
  rfl

theorem isLocalHost_ipv4 (address : UInt32) : r.isLocalHost (.ipv4 address) = r.blocked4 address :=
  rfl

theorem isLocalHost_ipv6 (address : UInt64 × UInt64) :
    r.isLocalHost (.ipv6 address) = r.blocked6 address :=
  rfl

/-- A page on a public IPv4 address is refused, whichever names are reserved. -/
theorem a_page_on_a_public_ipv4_address_is_refused {m : Mode} (h : m ≠ .navigate)
    (address : UInt32) (notLocal : r.blocked4 address = false) :
    r.mayReach m (.tuple (.ipv4 address)) = false :=
  a_public_page_is_refused h _ notLocal

/-- A page on a blocked IPv4 address may connect, whichever names are reserved. -/
theorem a_page_on_a_local_ipv4_address_is_allowed (m : Mode) (address : UInt32)
    (isLocalHost : r.blocked4 address = true) : r.mayReach m (.tuple (.ipv4 address)) = true :=
  a_local_page_is_allowed m _ isLocalHost

end Rules

/-! ## The name rule -/

namespace Name

/-! ### Bytes -/

/-- Lower-casing twice is lower-casing once. -/
theorem lower_lower : ∀ b : UInt8, lower (lower b) = lower b := by decide

/-- Lower-casing after upper-casing is lower-casing. -/
theorem lower_upper : ∀ b : UInt8, lower (upper b) = lower b := by decide

/-- Lower-casing fixes the dot. -/
theorem lower_dot : lower 0x2E = 0x2E := by decide

/-- Only the dot lower-cases to the dot. -/
theorem lower_eq_dot_iff : ∀ b : UInt8, lower b = 0x2E ↔ b = 0x2E := by decide

/-! ### Equality and endings, ASCII case aside -/

/-- Two names are equal, ASCII case aside, exactly when their lower-case forms
are. -/
theorem eqIgnoreCase_map_lower (l s : List UInt8) :
    eqIgnoreCase (l.map lower) s = eqIgnoreCase l s := by
  induction l generalizing s with
  | nil => cases s <;> rfl
  | cons a rest ih =>
    cases s with
    | nil => rfl
    | cons b rest' =>
      simp only [List.map_cons, eqIgnoreCase, ih]
      rw [lower_lower]

theorem eqIgnoreCase_refl (l : List UInt8) : eqIgnoreCase l l = true := by
  induction l with
  | nil => rfl
  | cons a rest ih => simp [eqIgnoreCase, ih]

/-- Equal names, ASCII case aside, have the same length. -/
theorem length_eq_of_eqIgnoreCase {l s : List UInt8} (h : eqIgnoreCase l s = true) :
    l.length = s.length := by
  induction l generalizing s with
  | nil =>
    cases s with
    | nil => rfl
    | cons b rest' => simp [eqIgnoreCase] at h
  | cons a rest ih =>
    cases s with
    | nil => simp [eqIgnoreCase] at h
    | cons b rest' =>
      simp only [eqIgnoreCase, Bool.and_eq_true] at h
      simp only [List.length_cons]
      rw [ih h.2]

/-- The tails of a mapped name are the mapped tails. -/
theorem tails_map (f : UInt8 → UInt8) (l : List UInt8) :
    tails (l.map f) = (tails l).map (fun tail => tail.map f) := by
  induction l with
  | nil => rfl
  | cons a rest ih => simp [tails, ih]

theorem any_map_tail {f : List UInt8 → List UInt8} {p : List UInt8 → Bool}
    (l : List (List UInt8)) : (l.map f).any p = l.any (fun tail => p (f tail)) := by
  induction l with
  | nil => rfl
  | cons a rest ih => simp [List.any_cons, ih]

theorem any_congr {p q : List UInt8 → Bool} (l : List (List UInt8))
    (h : ∀ tail, tail ∈ l → p tail = q tail) : l.any p = l.any q := by
  induction l with
  | nil => rfl
  | cons a rest ih =>
    rw [List.any_cons, List.any_cons, h a (List.mem_cons_self ..),
      ih (fun tail ht => h tail (List.mem_cons_of_mem _ ht))]

theorem endsIgnoreCase_nil (s : List UInt8) : endsIgnoreCase [] s = eqIgnoreCase [] s := by
  unfold endsIgnoreCase; simp [tails]

theorem endsIgnoreCase_cons (a : UInt8) (l s : List UInt8) :
    endsIgnoreCase (a :: l) s = (eqIgnoreCase (a :: l) s || endsIgnoreCase l s) := by
  unfold endsIgnoreCase; rfl

/-- A name that equals a suffix, ASCII case aside, ends with it, whatever is put
in front. -/
theorem endsIgnoreCase_append_of_eq {l s : List UInt8} (h : eqIgnoreCase l s = true)
    (p : List UInt8) : endsIgnoreCase (p ++ l) s = true := by
  induction p with
  | nil =>
    rw [List.nil_append]
    cases l with
    | nil => simpa [endsIgnoreCase_nil] using h
    | cons a rest => rw [endsIgnoreCase_cons, h, Bool.true_or]
  | cons a p' ih => rw [List.cons_append, endsIgnoreCase_cons, ih, Bool.or_true]

/-- A name that ends with a suffix still does once a byte is put in front of it,
and anything in front of that. -/
theorem endsIgnoreCase_cons_append {l : List UInt8} (b : UInt8) (p : List UInt8)
    (s : List UInt8) (h : endsIgnoreCase l s = true) : endsIgnoreCase (p ++ b :: l) s = true := by
  induction p with
  | nil => rw [List.nil_append, endsIgnoreCase_cons, h, Bool.or_true]
  | cons a p' ih => rw [List.cons_append, endsIgnoreCase_cons, ih, Bool.or_true]

/-- Lower-casing a name does not change what it ends with, ASCII case aside. -/
theorem endsIgnoreCase_map_lower (l s : List UInt8) :
    endsIgnoreCase (l.map lower) s = endsIgnoreCase l s := by
  unfold endsIgnoreCase
  rw [tails_map, any_map_tail]
  exact any_congr _ (fun tail _ => eqIgnoreCase_map_lower tail s)

/-! ### The dot of the root -/

/-- A name that does not end in the dot is kept as it is. -/
theorem withoutRootDot_of_not_endsWithDot {l : List UInt8} (h : endsWithDot l = false) :
    withoutRootDot l = l := by
  induction l with
  | nil => rfl
  | cons a rest ih =>
    cases rest with
    | nil =>
      show (if a == 0x2E then [] else [a]) = [a]
      have h' : (a == 0x2E) = false := h
      rw [h']
      rfl
    | cons b rest' =>
      have h' : endsWithDot (b :: rest') = false := h
      show a :: withoutRootDot (b :: rest') = a :: (b :: rest')
      rw [ih h']

/-- What dropping the dot does to a name that got one more byte at the end. -/
theorem withoutRootDot_snoc (l : List UInt8) (b : UInt8) :
    withoutRootDot (l ++ [b]) = l ++ (if b == 0x2E then [] else [b]) := by
  induction l with
  | nil =>
    simp only [List.nil_append]
    rfl
  | cons c l' ih =>
    cases l' with
    | nil =>
      simp only [List.singleton_append]
      rfl
    | cons d l'' =>
      rw [List.cons_append] at ih
      rw [List.cons_append, List.cons_append]
      show c :: withoutRootDot (d :: (l'' ++ [b])) =
        c :: (d :: (l'' ++ (if b == 0x2E then [] else [b])))
      exact congrArg (List.cons c) ih

/-- Putting a label and a dot in front of a non-empty name only adds to what is
in front of the name. -/
theorem withoutRootDot_append_dot : ∀ (label l : List UInt8), l ≠ [] →
    withoutRootDot (label ++ 0x2E :: l) = label ++ 0x2E :: withoutRootDot l
  | [], l, h => by
      cases l with
      | nil => exact absurd rfl h
      | cons x l' => rfl
  | [y], l, h => by
      cases l with
      | nil => exact absurd rfl h
      | cons x l' =>
          simp only [List.singleton_append]
          rfl
  | a :: c :: label', l, h => by
      have e := withoutRootDot_append_dot (c :: label') l h
      simp only [List.cons_append] at e ⊢
      show a :: withoutRootDot (c :: (label' ++ 0x2E :: l)) =
        a :: (c :: (label' ++ 0x2E :: withoutRootDot l))
      exact congrArg (List.cons a) e

/-- Lower-casing a name commutes with dropping the dot. -/
theorem withoutRootDot_map_lower (l : List UInt8) :
    withoutRootDot (l.map lower) = (withoutRootDot l).map lower := by
  induction l with
  | nil => rfl
  | cons a rest ih =>
    cases rest with
    | nil =>
      show (if lower a == 0x2E then [] else [lower a]) =
        List.map lower (if a == 0x2E then [] else [a])
      by_cases h : a = 0x2E
      · subst h
        rfl
      · have h' : lower a ≠ 0x2E := fun e => h (lower_eq_dot_iff a |>.mp e)
        have h1 : ¬ ((lower a == 0x2E) = true) := fun e => h' (by simpa using e)
        have h2 : ¬ ((a == 0x2E) = true) := fun e => h (by simpa using e)
        rw [ite_eq_right h1, ite_eq_right h2]
        rfl
    | cons b rest' =>
      show lower a :: withoutRootDot (List.map lower (b :: rest')) =
        lower a :: List.map lower (withoutRootDot (b :: rest'))
      exact congrArg (List.cons (lower a)) ih

/-! ### Reserved names -/

/-- A name means the same in lower case. -/
theorem isLocal_map_lower (l : List UInt8) : isLocal (l.map lower) = isLocal l := by
  unfold isLocal
  rw [withoutRootDot_map_lower, eqIgnoreCase_map_lower, endsIgnoreCase_map_lower,
    endsIgnoreCase_map_lower]

/-- A name means the same in any case. -/
theorem isLocal_map_upper (l : List UInt8) : isLocal (l.map upper) = isLocal l := by
  have e : List.map lower (List.map upper l) = List.map lower l := by
    induction l with
    | nil => rfl
    | cons a rest ih =>
      show lower (upper a) :: List.map lower (List.map upper rest) = lower a :: List.map lower rest
      rw [lower_upper, ih]
  calc
    isLocal (List.map upper l) = isLocal (List.map lower (List.map upper l)) :=
      (isLocal_map_lower _).symm
    _ = isLocal (List.map lower l) := congrArg isLocal e
    _ = isLocal l := isLocal_map_lower l

/-- A name that does not end in the dot of the root means the same when it is
qualified by adding it. -/
theorem isLocal_qualified {l : List UInt8} (h : endsWithDot l = false) :
    isLocal (l ++ [0x2E]) = isLocal l := by
  unfold isLocal
  rw [withoutRootDot_snoc l 0x2E]
  have hd : ((0x2E : UInt8) == 0x2E) = true := rfl
  rw [ite_eq_left hd, List.append_nil, withoutRootDot_of_not_endsWithDot h]

/-- Whatever is put in front of a local name leaves it local. -/
theorem isLocal_subdomain {l : List UInt8} (h : isLocal l = true) (hne : l ≠ [])
    (label : List UInt8) : isLocal (label ++ 0x2E :: l) = true := by
  have h' : (eqIgnoreCase (withoutRootDot l) localhost = true ∨
      endsIgnoreCase (withoutRootDot l) dotLocalhost = true) ∨
      endsIgnoreCase (withoutRootDot l) dotLocal = true := by
    simpa [isLocal, Bool.or_eq_true] using h
  unfold isLocal
  rw [withoutRootDot_append_dot label l hne]
  rcases h' with (h1 | h2) | h3
  · have e : eqIgnoreCase (0x2E :: withoutRootDot l) dotLocalhost = true := by
      simp only [dotLocalhost, eqIgnoreCase, lower_dot, beq_self_eq_true]
      exact h1
    rw [endsIgnoreCase_append_of_eq e label]
    simp
  · rw [endsIgnoreCase_cons_append 0x2E label dotLocalhost h2]
    simp
  · rw [endsIgnoreCase_cons_append 0x2E label dotLocal h3]
    simp

/-! ### The examples, as the crate's tests state them -/

theorem example_localhost : isLocal localhost = true := by decide

theorem example_localhost_qualified : isLocal (localhost ++ [0x2E]) = true := by decide

theorem example_localhost_upper : isLocal (localhost.map upper) = true := by decide

theorem example_subdomain : isLocal (0x61 :: 0x70 :: 0x69 :: 0x2E :: localhost) = true := by decide

theorem example_mdns : isLocal (dotLocal ++ [0x2E]) = true := by decide

/-- The dot is ignored once: with two dots at the end this is not a name. -/
theorem example_two_dots : isLocal (dotLocal ++ [0x2E, 0x2E]) = false := by decide

theorem example_empty : isLocal [] = false := by decide

theorem example_public : isLocal (0x65 :: 0x78 :: 0x61 :: 0x6D :: 0x70 :: 0x6C :: 0x65 :: []) = false :=
  by decide

end Name

-- No proof here depends on anything but Lean's logic.
#print axioms Rules.mayReach_eq
#print axioms Rules.refused_means_not_a_file_or_not_local
#print axioms Name.isLocal_map_upper
#print axioms Name.isLocal_qualified
#print axioms Name.isLocal_subdomain
