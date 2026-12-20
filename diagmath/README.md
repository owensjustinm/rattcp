# diagmath

Five small arithmetic functions that rattcp's throughput diagnosis needs, written in plain Rattle and **proved**: Rattle's prover has checked that each one does exactly what its contract says, for every possible input.

This crate is not wired into `rattcp` yet. The `--diagnose` code in `../src/` is separate, unproved code in the Rust dialect.

## What is proved

For every function below, and for all arguments that meet its `requires`:

- it cannot overflow, divide by zero, index out of bounds or panic;
- it terminates;
- its result meets every `ensures` clause.

Nothing is checked at run time. In a clause, numbers are natural numbers: `+` and `*` never wrap, `-` stops at 0 and `/` rounds down.

| Function | What the contract says | Needs |
|---|---|---|
| `delta_u32(prev, cur)` | The result is `(cur + 2^32 − prev) mod 2^32`. It equals `cur − prev` when `prev ≤ cur`, and `result + prev = cur + 2^32` when the counter wrapped. | nothing |
| `fraction_ppm(part, whole)` | The result is `⌊part · 10^6 / whole⌋` when `part < whole`, exactly 1,000,000 when `part ≥ whole > 0`, and 0 when `whole = 0`. It is never above 1,000,000. | nothing |
| `bucket_step(tokens, burst, rate, dt_us, size)` | Returns the tokens left and whether the packet passed, equal to the model in `specs/Bucket.antt`: refill by `⌊rate · dt_us / 10^6⌋`, stop at `burst`, pass if `size` fits, and take `size` only then. The tokens left never exceed `burst`. | `tokens ≤ burst` |
| `mathis_rate_bps(mss, rtt_us, events, packets)` | With `top = 96·10^12 · mss² · packets` and `bottom = events · rtt_us²`: `result² · bottom ≤ top < (result + 1)² · bottom`. That makes the result the floor of the real number `8·MSS/RTT · √(3/2) · √(packets/events)` in bits per second, with no intermediate rounding. | `rtt_us > 0`, `events > 0`, `packets < 2^40` |
| `max_residual(samples, rate, intercept)` | The result equals `specs.max_residual`: the largest `|bytes·10^6 − (intercept·10^6 + rate·t)|` over the samples, in millionths of a byte, and 0 for no samples. | `rate < 2^48` |

Four theorems about the models are proved too, in `lemmas/`:

- **Token bucket bound** (`lemmas/Bucket.antt`, `passed_bound`). From any state with `tokens ≤ burst`, a run of packets lasting `T` microseconds passes at most `burst + ⌊rate · T / 10^6⌋` bytes, whatever the packet sizes and spacing. The refill is rounded down at each packet, and the theorem covers that rounding (`earned_over_le`).
- **Token bucket cap** (`tokens_capped`). The bucket never holds more than `burst`.
- **Residual is an upper bound** (`lemmas/Models.antt`, `bounds_each`). No sample is farther from the line than `max_residual`.
- **Residual is reached** (`reached`). Unless the list is empty, some sample's residual equals `max_residual`.

`selfcheck/` is a small program whose `main` is proved to return 0. It calls `delta_u32`, `fraction_ppm`, `bucket_step` and `max_residual` on fixed inputs and compares the answers with hand-worked values. The proof uses only the library's contracts, so it also shows those contracts are strong enough to fix each answer. It is a fully verified executable, which is what makes a library's theorems count under Rattle's rules.

## What is not proved

- **Nothing about networks.** The proofs say the code computes the stated formulas. They do not say the Mathis model fits a given path, that a real policer is a token bucket, or that any diagnosis verdict is correct.
- **No link from the code to the sequence theorem.** `passed_bound` is about the model in `specs/Bucket.antt`. `bucket_step` is proved equal to one step of that model, but no Rattle function that loops over packets is proved equal to `bytes_passed`.
- **`mathis_rate_bps` is not in `selfcheck`.** Its contract brackets the answer between two squares, and the default tactic does not find the one integer that fits. Its concrete values are covered only by a run-time test.
- **Mathis and residual input limits.** The contracts say nothing outside `packets < 2^40` and `rate < 2^48`. A proved caller must establish those. Nothing checks them at run time, so an unproved caller that breaks them can get a wrong answer or a crash with no panic message. The same goes for `tokens ≤ burst`, `rtt_us > 0` and `events > 0`.
- **Nothing in `rattcp` itself.** `../src/` is built with `--unproved`, and no theorem covers it, whether or not it calls this crate.

Nothing in this crate is opted out: there is no `proved = False`, no `unproved` marking, no axiom and no foreign code.

## How the contracts were sanity-checked

Thirteen deliberate bugs were put into `src/lib.rt` one at a time (swapped operands, a wrong constant, `<` for `<=`, a missing cap, a dropped precondition, and so on). The proved build refused all thirteen. Falsified versions of `passed_bound`, `bounds_each` and `reached` were refused as well, and so was a wrong expected value in `selfcheck`.

`src/tests.rt` holds five run-time tests with hand-worked values. One of them caught a mistake in my own hand calculation for Mathis (70,937,222, not 70,937,223); the code was right.

## Checking it yourself

You need a Rattle checkout whose compiler has been bootstrapped (`rattle/build/rattle` exists), and Bazelisk on `PATH` as `bazel`.

```sh
RATTLE_HOME=/path/to/rattle-checkout/rattle ./check.sh
```

Exit status 0 means every contract, invariant, lemma and test checked, and `selfcheck` exited 0. The script proves `//:diagmath`, proves and runs `//:diagmath_test`, and proves `//selfcheck`.

While editing, `bazel run --override_module=rattle=$RATTLE_HOME //:diagmath.dev` re-checks only what changed and prints the open goals. It gives no verdict; only a build does. (Or put your path in `MODULE.bazel` and drop the flag.)

Measured on the build host (128 cores; the prover used 12 threads), Rattle commit `3237c14`:

| Run | Time |
|---|---|
| `./check.sh` from a clean Bazel output | 2 min 58 s |
| `./check.sh` after an edit to this crate | 4–6 s |
| `bazel run //:diagmath.dev` after an edit | about 3 s |

Almost all of the clean run is Rattle re-checking its own standard library, which every Bazel module does once. Bazel's output for this module takes about 7.4 GB under `~/.cache/bazel`; the crate's own files are about 130 KB.

## What you are trusting

A passing build is only as good as Rattle's trusted base, described in `rattle/docs/THREAT_MODEL.md` upstream. In short:

- **The proof checker.** AnTT's kernel and elaborator are new, and upstream says no person has read the kernel line by line.
- **The front end.** Proofs are about the compiler's intermediate form, so a bug in lowering source or reading a contract means the wrong program or statement is verified. Upstream lists known front-end bugs.
- **The machine model.** An x86-64-v3 processor that the model covers, and a kernel behaving as Linux 6.18 intends. Nothing checks this at run time.
- **The standard library's contracts**, the `rattle` executable and its bootstrap, and Bazel with its caches.
- **You still have to read the contracts.** Proofs cannot cheat, but a contract can say less than it appears to. The statements to review are the `requires`/`ensures` in `src/lib.rt`, `specs/`, and the theorem statements in `lemmas/`. The files in `proofs/` need no review.

Rattle is a days-old research preview, and upstream expects more bugs to be found.

## Using it from rattcp

The crate links into an unproved Rust-dialect build as an extra crate input. This was tried with a small `main.rs` calling all five functions, which printed the expected values:

```sh
rattle build --unproved -O3 --crate-name rattcp --output build/rattcp \
    --library-crates core,os,access,heap,global,alloc,std \
    core=... os=... access=... heap=... global=... alloc=... std=... \
    diagmath=diagmath/src/lib.rt,core \
    rattcp=src/main.rs,core,std,diagmath
```

Calls are then written `diagmath::fraction_ppm(lost, sent)`. The compiler prints `note: this build checks no proof, so no theorem covers it`, and that is accurate: in an unproved executable these functions are ordinary code whose proofs were checked separately, and the caller is on its own for the `requires` clauses. The guarantees become real for `rattcp` only if the calling code is proved too.

## Layout

| Path | Contents |
|---|---|
| `src/lib.rt` | The five functions and their contracts |
| `src/tests.rt` | Run-time tests |
| `specs/` | The models the contracts refer to |
| `lemmas/` | Theorems about the models, importable by other crates |
| `proofs/` | Answers to the goals the default tactic leaves, and the loop invariant |
| `selfcheck/` | The verified program |
| `check.sh` | Proves and tests everything |
