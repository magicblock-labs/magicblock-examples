# ⚙️ Crank Counter

Simple counter program using Anchor and Ephemeral Rollups with scheduled cranks for automatic execution.

## Software Packages

This program has utilized the following software packages.

| Software   | Version | Installation Guide                                              |
| ---------- | ------- | --------------------------------------------------------------- |
| **Solana** | 3.1.9   | [Install Solana](https://docs.anza.xyz/cli/install)             |
| **Rust**   | 1.89.0  | [Install Rust](https://www.rust-lang.org/tools/install)         |
| **Anchor** | 1.0.2   | [Install Anchor](https://www.anchor-lang.com/docs/installation) |
| **Node**   | 24.10.0 | [Install Node](https://nodejs.org/en/download/current)          |

```sh
agave-install init 3.1.9
rustup install 1.89.0
avm use 1.0.2
```

## Build and Test

Install dependencies and build the program:

```bash
yarn
yarn build
```

This example runs against a **local MagicBlock cluster** — a base Solana validator plus an Ephemeral Rollup, fronted by the Query Filtering Service. Start it in one terminal and leave it running:

```bash
yarn setup
```

`yarn setup` runs `SETUP_ONLY=1 ./scripts/test-locally.sh crank-counter` from the repo root: it builds this example, boots the validators, and holds them until you press a key.

Then, in a second terminal, run this example's tests against that cluster:

```bash
yarn test:local
```

`test:local` sources `scripts/local-env.sh` so the SDK targets the local cluster (without it the tests fall back to devnet).

> Tip: to build and run **every** example end-to-end (what CI does), run the repo-root `./scripts/test-locally.sh` directly.

## ⏱️ Scheduling a Crank

This example schedules an instruction to run automatically on the Ephemeral Rollup with a [Hydra](https://github.com/magicblock-labs/hydra) crank. After delegating the counter PDA, `schedule_increment` CPIs into the Hydra ephemeral program to create a crank that calls `increment` every `interval_slots` ER slots, for `iterations` runs — no client transaction needed per tick.

The delegated counter sponsors the crank's ephemeral rent (it is funded with `CRANK_SPONSOR_LAMPORTS` in `initialize`), so the crank PDA is `[b"crank", counter, seed]` under the Hydra ephemeral program. The program stores that address in the counter:

```rust
let (expected_crank, _) = find_ephemeral_crank_pda(&counter.key().to_bytes(), &seed);

hydra_cpi::create(
    &counter, &crank, &vault, &magic_program,
    &CreateArgs {
        seed,
        authority: payer.key().to_bytes(), // can cancel the crank
        start_slot: Clock::get()?.slot + args.interval_slots,
        interval_slots: args.interval_slots,
        remaining: args.iterations,
        priority_tip: 0,
        cu_limit: 0,
        scheduled: &[ScheduledIx {
            program_id: crate::ID.to_bytes(),
            // No signers allowed, and do not list the crank PDA itself.
            metas: &[
                SchedMeta::writable(counter.key().to_bytes()),
                SchedMeta::readonly(INSTRUCTIONS_SYSVAR_ID.to_bytes()),
            ],
            data: &increment_data,
        }],
    },
    &[&[COUNTER_SEED, &[bump]]], // the counter PDA signs as sponsor
)?;
counter.crank = crank.key();
```

## 🔐 Verifying the Crank

`increment` is not permissionless: it only runs when executed by the counter's own crank. Hydra runs a crank as a top-level `Trigger` instruction followed by the scheduled instructions, so `increment` reads the instructions sysvar and checks that the preceding `Trigger` belongs to the expected crank:

```rust
use ephemeral_rollups_sdk::crank::hydra::require_hydra_crank;

pub fn increment(ctx: Context<Increment>) -> Result<()> {
    // `0` = first scheduled instruction of the crank.
    require_hydra_crank(&ctx.accounts.instructions_sysvar, &ctx.accounts.counter.crank, 0)?;
    // ...
}
```

Calling `increment` directly fails with `IncorrectAuthority`. This replaces the deprecated check that the legacy crank signer PDA (`b"crank-executor"`) signed the instruction.

Running the cranks locally needs `ephemeral-validator` 2.0 or newer, which ships `hydra-cranker`; `scripts/test-locally.sh` starts it with the stack.
