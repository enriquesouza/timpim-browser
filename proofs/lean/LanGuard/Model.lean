/-
A model of the decision of the Local Network Access guard of the timpim browser
(the fork of Servo), in Lean 4.

The Rust code is `components/lan_guard/src/lib.rs`. What is modelled here:

- the decision for a request and an origin (`may_reach_local_network`), for any
  address rules at all: the theorems about it hold whichever ranges are blocked
  and whichever names are reserved;
- the name rule (`is_local_domain`), concretely, over the bytes of the name.

What is not modelled here: the address ranges. They are bit tests, which the Kani
harnesses in `../kani` prove exhaustively on the real code.
-/

/-- What a request is for. Mirrors `Mode`: only a navigation is exempt from the
guard, so every other variant only has to be distinct from `navigate`. -/
inductive Mode : Type where
  | navigate : Mode
  | sameOrigin : Mode
  | noCors : Mode
  | cors : Mode
  | websocket : Mode
  deriving DecidableEq, Repr

/-- The host of an origin, as the URL parser normalised it. Mirrors `Host`; an
IPv6 address is its two halves. -/
inductive Host : Type where
  | domain : List UInt8 → Host
  | ipv4 : UInt32 → Host
  | ipv6 : UInt64 × UInt64 → Host
  deriving DecidableEq, Repr

/-- The part of an origin the guard looks at. Mirrors `Origin`. -/
inductive Origin : Type where
  /-- A context that has no script global of its own. -/
  | client : Origin
  /-- An opaque origin; `true` for the opaque origin of a local file. -/
  | opaque : Bool → Origin
  /-- A scheme, host and port tuple. The scheme and the port play no part. -/
  | tuple : Host → Origin
  deriving DecidableEq, Repr

/-- The three judgements the guard is built on, left abstract so that the
theorems about the decision hold for any address rules and any reserved
names. -/
structure Rules : Type 1 where
  /-- Whether an IPv4 address falls into a range web content must not connect to. -/
  blocked4 : UInt32 → Bool
  /-- Whether an IPv6 address does. -/
  blocked6 : UInt64 × UInt64 → Bool
  /-- Whether a name is reserved for the local network, `Name.isLocal`. -/
  localName : List UInt8 → Bool

namespace Rules

/-- Mirrors `is_local_host`: a name is judged by name, an address by address. -/
def isLocalHost (r : Rules) : Host → Bool
  | .domain name => r.localName name
  | .ipv4 address => r.blocked4 address
  | .ipv6 address => r.blocked6 address

/-- Mirrors `may_reach_local_network`. -/
def mayReach (r : Rules) : Mode → Origin → Bool
  | .navigate, _ => true
  | _, .client => true
  | _, .opaque file => file
  | _, .tuple host => r.isLocalHost host

/-- Who may reach the local network with a request that is not a navigation:
a context without an origin, the opaque origin of a local file, and a page that
is itself local. -/
def allows (r : Rules) : Origin → Bool
  | .client => true
  | .opaque file => file
  | .tuple host => r.isLocalHost host

end Rules

namespace Name

/-- Lower-case of an ASCII letter; any other byte is kept. -/
def lower (b : UInt8) : UInt8 :=
  if 0x41 ≤ b && b ≤ 0x5A then b + 0x20 else b

/-- Upper-case of an ASCII letter; any other byte is kept. -/
def upper (b : UInt8) : UInt8 :=
  if 0x61 ≤ b && b ≤ 0x7A then b - 0x20 else b

/-- Whether two names are equal, ASCII case aside. -/
def eqIgnoreCase : List UInt8 → List UInt8 → Bool
  | [], [] => true
  | a :: as, b :: bs => lower a == lower b && eqIgnoreCase as bs
  | _, _ => false

/-- Every tail of a name, the whole name included and the empty one last. -/
def tails : List UInt8 → List (List UInt8)
  | [] => [[]]
  | name@(_ :: rest) => name :: tails rest

/-- Whether a name ends with a suffix, ASCII case aside: some tail of the name
is the suffix. -/
def endsIgnoreCase (name suffix : List UInt8) : Bool :=
  (tails name).any fun tail => eqIgnoreCase tail suffix

/-- Whether a name ends in the dot of the root. -/
def endsWithDot : List UInt8 → Bool
  | [] => false
  | [b] => b == 0x2E
  | _ :: rest => endsWithDot rest

/-- A name with the dot of the root dropped, when it ends in one. Only one dot
is dropped: `printer.local..` is not a name. -/
def withoutRootDot : List UInt8 → List UInt8
  | [] => []
  | [b] => if b == 0x2E then [] else [b]
  | b :: rest => b :: withoutRootDot rest

/-- `localhost`. -/
def localhost : List UInt8 :=
  [0x6C, 0x6F, 0x63, 0x61, 0x6C, 0x68, 0x6F, 0x73, 0x74]

/-- `.localhost`. -/
def dotLocalhost : List UInt8 :=
  0x2E :: localhost

/-- `.local`, the names of mDNS. -/
def dotLocal : List UInt8 :=
  [0x2E, 0x6C, 0x6F, 0x63, 0x61, 0x6C]

/-- Mirrors `is_local_domain`: `localhost` and its subdomains, and the names
that end in `.local`, ASCII case aside, with the dot of the root ignored. -/
def isLocal (name : List UInt8) : Bool :=
  eqIgnoreCase (withoutRootDot name) localhost ||
    endsIgnoreCase (withoutRootDot name) dotLocalhost ||
    endsIgnoreCase (withoutRootDot name) dotLocal

end Name
