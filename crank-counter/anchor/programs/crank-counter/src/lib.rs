use anchor_lang::prelude::*;
use anchor_lang::solana_program::sysvar::SysvarId;
use anchor_lang::system_program::{transfer, Transfer};
use ephemeral_rollups_sdk::anchor::{commit, delegate, ephemeral};
use ephemeral_rollups_sdk::consts::{EPHEMERAL_VAULT_ID, MAGIC_PROGRAM_ID};
use ephemeral_rollups_sdk::cpi::DelegateConfig;
use ephemeral_rollups_sdk::crank::hydra::{
    ephemeral as hydra_cpi, find_ephemeral_crank_pda, require_hydra_crank, CreateArgs,
};
use ephemeral_rollups_sdk::ephem::MagicIntentBundleBuilder;
use ephemeral_rollups_sdk::ephemeral_accounts::rent as ephemeral_rent;
use hydra_api::instruction::{SchedMeta, ScheduledIx};
use hydra_api::state::{crank_account_size, region_len_for};

declare_id!("6avjV8kWVhVf2NX6ZeE7SaqyqjRnCD6JDwhiUH6yFymz");

pub const COUNTER_SEED: &[u8] = b"counter";

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct ScheduleIncrementArgs {
    /// Arbitrary crank seed: the crank PDA is `[b"crank", counter, seed]`.
    pub seed: [u8; 32],
    /// Ephemeral Rollup slots between executions.
    pub interval_slots: u64,
    /// Number of times to execute the increment.
    pub iterations: u64,
}

#[ephemeral]
#[program]
pub mod anchor_counter {
    use super::*;

    /// Initialize the counter and fund it to sponsor its crank on the ER.
    pub fn initialize(ctx: Context<Initialize>) -> Result<()> {
        // The counter pays the crank's ephemeral rent on the ER, where the user's
        // wallet cannot, so top it up here with exactly what that crank costs.
        let counter_info = ctx.accounts.counter.to_account_info();
        let (metas, data) = scheduled_increment(&counter_info.key());
        let needed =
            Rent::get()?.minimum_balance(counter_info.data_len()) + crank_rent(&metas, &data);
        let missing = needed.saturating_sub(counter_info.lamports());
        if missing > 0 {
            transfer(
                CpiContext::new(
                    ctx.accounts.system_program.key(),
                    Transfer {
                        from: ctx.accounts.user.to_account_info(),
                        to: counter_info,
                    },
                ),
                missing,
            )?;
        }

        let counter = &mut ctx.accounts.counter;
        counter.count = 0;
        counter.crank = Pubkey::default();
        msg!("PDA {} count: {}", counter.key(), counter.count);
        Ok(())
    }

    /// Increment the counter. Only callable by the crank created in `schedule_increment`.
    pub fn increment(ctx: Context<Increment>) -> Result<()> {
        // Hydra executes a crank as a top-level `Trigger` followed by the scheduled
        // instructions. Reading the instructions sysvar proves this instruction is the
        // first (`0`) scheduled instruction of *our* crank, not a direct call.
        require_hydra_crank(
            &ctx.accounts.instructions_sysvar.to_account_info(),
            &ctx.accounts.counter.crank,
            0,
        )?;

        let counter = &mut ctx.accounts.counter;
        counter.count += 1;
        if counter.count > 1000 {
            counter.count = 0;
        }
        msg!("PDA {} count: {}", counter.key(), counter.count);
        Ok(())
    }

    /// Creates a Hydra crank on the Ephemeral Rollup that calls `increment`.
    /// The delegated counter sponsors the crank, so the crank PDA is
    /// `[b"crank", counter, seed]` under the Hydra ephemeral program.
    pub fn schedule_increment(
        ctx: Context<ScheduleIncrement>,
        args: ScheduleIncrementArgs,
    ) -> Result<()> {
        let seed = args.seed;
        let (expected_crank, _) =
            find_ephemeral_crank_pda(&ctx.accounts.counter.key().to_bytes(), &seed);
        require_keys_eq!(
            ctx.accounts.crank.key(),
            Pubkey::new_from_array(expected_crank.to_bytes()),
            ErrorCode::ConstraintSeeds
        );

        let (increment_metas, increment_data) = scheduled_increment(&ctx.accounts.counter.key());

        hydra_cpi::create(
            &ctx.accounts.counter.to_account_info(),
            &ctx.accounts.crank.to_account_info(),
            &ctx.accounts.vault.to_account_info(),
            &ctx.accounts.magic_program.to_account_info(),
            &CreateArgs {
                seed,
                // The payer can cancel the crank.
                authority: ctx.accounts.payer.key().to_bytes(),
                // First run one interval from now. Hydra advances `next_exec_slot` by
                // `interval_slots` per run, so a past start slot would fire back-to-back.
                start_slot: Clock::get()?.slot + args.interval_slots,
                interval_slots: args.interval_slots,
                remaining: args.iterations,
                priority_tip: 0,
                cu_limit: 0,
                scheduled: &[ScheduledIx {
                    program_id: crate::ID.to_bytes(),
                    metas: &increment_metas,
                    data: &increment_data,
                }],
            },
            &[&[COUNTER_SEED, &[ctx.bumps.counter]]],
        )?;

        // Remember which crank is allowed to call `increment`.
        ctx.accounts.counter.crank = ctx.accounts.crank.key();
        Ok(())
    }

    /// Delegate the account to the delegation program
    /// Set specific validator based on ER, see https://docs.magicblock.gg/pages/get-started/how-integrate-your-program/local-setup
    pub fn delegate(ctx: Context<DelegateInput>) -> Result<()> {
        ctx.accounts.delegate_pda(
            &ctx.accounts.payer,
            &[COUNTER_SEED],
            DelegateConfig {
                // Optionally set a specific validator from the first remaining account
                validator: ctx.remaining_accounts.first().map(|acc| acc.key()),
                ..Default::default()
            },
        )?;
        Ok(())
    }

    /// Undelegate the account from the delegation program
    pub fn undelegate(ctx: Context<UndelegateInput>) -> Result<()> {
        MagicIntentBundleBuilder::new(
            ctx.accounts.payer.to_account_info(),
            ctx.accounts.magic_context.to_account_info(),
            ctx.accounts.magic_program.to_account_info(),
        )
        .commit_and_undelegate(&[ctx.accounts.counter.to_account_info()])
        .build_and_invoke()?;
        Ok(())
    }
}

/// The instruction the crank runs: `increment`. Hydra rejects signers in scheduled
/// instructions, and the crank PDA must not be listed: the instructions sysvar
/// authenticates it.
fn scheduled_increment(counter: &Pubkey) -> ([SchedMeta; 2], Vec<u8>) {
    (
        [
            SchedMeta::writable(counter.to_bytes()),
            SchedMeta::readonly(Instructions::id().to_bytes()),
        ],
        anchor_lang::InstructionData::data(&crate::instruction::Increment {}),
    )
}

/// Ephemeral rent of a crank account holding one scheduled instruction.
fn crank_rent(metas: &[SchedMeta], data: &[u8]) -> u64 {
    ephemeral_rent(crank_account_size(region_len_for(metas.len(), data.len())) as u32)
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(init_if_needed, payer = user, space = 8 + Counter::INIT_SPACE, seeds = [COUNTER_SEED], bump)]
    pub counter: Account<'info, Counter>,
    #[account(mut)]
    pub user: Signer<'info>,
    pub system_program: Program<'info, System>,
}

/// Add delegate function to the context
#[delegate]
#[derive(Accounts)]
pub struct DelegateInput<'info> {
    pub payer: Signer<'info>,
    /// CHECK The pda to delegate
    #[account(mut, del)]
    pub pda: UncheckedAccount<'info>,
}

/// Account for the increment instruction.
#[derive(Accounts)]
pub struct Increment<'info> {
    #[account(mut, seeds = [COUNTER_SEED], bump)]
    pub counter: Account<'info, Counter>,
    /// CHECK: Instructions sysvar, read to verify the Hydra crank caller.
    #[account(address = Instructions::id())]
    pub instructions_sysvar: UncheckedAccount<'info>,
}

/// Account for the increment instruction + manual commit.
#[commit]
#[derive(Accounts)]
pub struct UndelegateInput<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [COUNTER_SEED], bump)]
    pub counter: Account<'info, Counter>,
}

#[account]
#[derive(InitSpace)]
pub struct Counter {
    pub count: u64,
    /// The Hydra crank allowed to call `increment`.
    pub crank: Pubkey,
}

#[derive(Accounts)]
pub struct ScheduleIncrement<'info> {
    pub payer: Signer<'info>,
    /// Delegated counter; sponsors the crank's ephemeral rent.
    #[account(mut, seeds = [COUNTER_SEED], bump)]
    pub counter: Account<'info, Counter>,
    /// CHECK: Hydra crank PDA `[b"crank", counter, seed]`, checked in the handler.
    #[account(mut)]
    pub crank: UncheckedAccount<'info>,
    /// CHECK: Ephemeral rent vault.
    #[account(mut, address = EPHEMERAL_VAULT_ID)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: Magic program.
    #[account(address = MAGIC_PROGRAM_ID)]
    pub magic_program: UncheckedAccount<'info>,
    /// CHECK: Hydra ephemeral program, invoked via CPI.
    #[account(address = hydra_api::ephemeral::ID)]
    pub hydra_program: UncheckedAccount<'info>,
}
