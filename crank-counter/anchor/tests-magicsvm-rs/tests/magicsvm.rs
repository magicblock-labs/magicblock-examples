use {
    anchor_lang::{
        prelude::{Instructions, Pubkey, Rent},
        solana_program::sysvar::SysvarId,
        system_program, Id,
    },
    crank_counter::{accounts, instruction, ScheduleIncrementArgs, COUNTER_SEED},
    ephemeral_rollups_sdk::{
        consts::{EPHEMERAL_VAULT_ID, MAGIC_PROGRAM_ID},
        crank::hydra::find_ephemeral_crank_pda,
        ephemeral_accounts::rent as ephemeral_rent,
    },
    hydra_api::state::{crank_account_size, region_len_for},
    magicsvm::{MagicSVM, TransactionTarget},
    solana_address::Address,
    solana_clock::Clock,
    solana_instruction::{error::InstructionError, AccountMeta, Instruction},
    solana_keypair::Keypair,
    solana_native_token::LAMPORTS_PER_SOL,
    solana_signer::Signer,
    solana_transaction_error::TransactionError,
    test_utils::{
        account_u64, add_program, as_address, as_pubkey, boot, client_ix,
        delegate_buffer_pda_from_delegated_account_and_owner_program,
        delegation_metadata_pda_from_delegated_account,
        delegation_record_pda_from_delegated_account, is_delegated, program_id_from_idl, send_ix,
        sign_tx, DelegationProgram, MagicProgram, MAGIC_CONTEXT_ID,
    },
};

const INTERVAL_SLOTS: u64 = 2;
const ITERATIONS: u64 = 3;

fn program_id() -> Pubkey {
    as_pubkey(&program_id_from_idl(
        env!("CARGO_MANIFEST_DIR"),
        "anchor_counter.json",
    ))
}

fn ix(
    data: impl anchor_lang::InstructionData,
    accounts: impl anchor_lang::ToAccountMetas,
) -> Instruction {
    client_ix(as_address(program_id()), data, accounts)
}

fn count(svm: &MagicSVM, target: TransactionTarget, counter: &Address) -> u64 {
    account_u64(svm, target, counter, 8)
}

fn ephemeral_slot(svm: &MagicSVM) -> u64 {
    svm.ephemeral().get_sysvar::<Clock>().slot
}

/// The scheduled instruction, exactly as stored in the crank.
fn increment_ix(counter: Pubkey) -> Instruction {
    ix(
        instruction::Increment {},
        accounts::Increment {
            counter,
            instructions_sysvar: Instructions::id(),
        },
    )
}

/// What a Hydra cranker sends: `Trigger` followed by the crank's scheduled instructions.
fn trigger_ix(crank: Pubkey, cranker: Pubkey) -> Instruction {
    Instruction::new_with_bytes(
        hydra_api::ephemeral::ID,
        &[hydra_api::ix::TRIGGER],
        vec![
            AccountMeta::new(as_address(crank), false),
            AccountMeta::new(as_address(cranker), true),
            AccountMeta::new_readonly(as_address(Instructions::id()), false),
        ],
    )
}

/// Sends `instructions` to the ER.
fn try_send_er(
    svm: &mut MagicSVM,
    signer: &Keypair,
    instructions: &[Instruction],
) -> Result<(), TransactionError> {
    svm.expire_blockhash_for(TransactionTarget::Ephemeral);
    let tx = sign_tx(
        &[signer],
        instructions,
        svm.latest_blockhash_for(TransactionTarget::Ephemeral),
    );
    svm.send_transaction_to(TransactionTarget::Ephemeral, tx)
        .map(|_| ())
        .map_err(|failed| failed.err)
}

/// `require_hydra_crank` rejected instruction `index`.
fn rejected_by_crank_check(index: u8) -> Result<(), TransactionError> {
    Err(TransactionError::InstructionError(
        index,
        InstructionError::IncorrectAuthority,
    ))
}

#[test]
fn increment_only_runs_from_the_counter_crank() {
    let payer = Keypair::new();
    let mut svm = boot(
        env!("CARGO_MANIFEST_DIR"),
        "crank_counter",
        as_address(program_id()),
        &payer,
        2 * LAMPORTS_PER_SOL,
    );
    add_program(
        &mut svm,
        hydra_api::ephemeral::ID,
        concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/hydra_ephemeral.so"),
    );
    let user = as_pubkey(&payer.pubkey());
    let (counter, _) = Pubkey::find_program_address(&[COUNTER_SEED], &program_id());
    let counter_address = as_address(counter);

    send_ix(
        &mut svm,
        TransactionTarget::Base,
        &[&payer],
        ix(
            instruction::Initialize {},
            accounts::Initialize {
                counter,
                user,
                system_program: system_program::ID,
            },
        ),
        "initialize",
    );
    // Rent-exempt counter + exactly one crank's ephemeral rent: the scheduled
    // `increment` has 2 accounts and an 8-byte discriminator.
    let counter_size = 8 + 8 + 32;
    let crank_rent = ephemeral_rent(crank_account_size(region_len_for(2, 8)) as u32);
    assert_eq!(
        svm.get_balance(&counter_address),
        Some(Rent::default().minimum_balance(counter_size) + crank_rent)
    );
    let mut delegate = ix(
        instruction::Delegate {},
        accounts::DelegateInput {
            payer: user,
            buffer_pda: delegate_buffer_pda_from_delegated_account_and_owner_program(
                &counter,
                &program_id(),
            ),
            delegation_record_pda: delegation_record_pda_from_delegated_account(&counter),
            delegation_metadata_pda: delegation_metadata_pda_from_delegated_account(&counter),
            pda: counter,
            owner_program: program_id(),
            delegation_program: DelegationProgram::id(),
            system_program: system_program::ID,
        },
    );
    delegate
        .accounts
        .push(AccountMeta::new_readonly(svm.validator_identity(), false));
    send_ix(
        &mut svm,
        TransactionTarget::Base,
        &[&payer],
        delegate,
        "delegate",
    );
    assert!(is_delegated(&svm, &counter_address));

    // `increment` is not callable directly.
    assert_eq!(
        try_send_er(&mut svm, &payer, &[increment_ix(counter)]),
        rejected_by_crank_check(0),
        "direct increment"
    );

    // The delegated counter sponsors the crank: `[b"crank", counter, seed]`.
    let seed = [1; 32];
    let crank = as_pubkey(&find_ephemeral_crank_pda(&counter.to_bytes(), &seed).0);
    send_ix(
        &mut svm,
        TransactionTarget::Ephemeral,
        &[&payer],
        ix(
            instruction::ScheduleIncrement {
                args: ScheduleIncrementArgs {
                    seed,
                    interval_slots: INTERVAL_SLOTS,
                    iterations: ITERATIONS,
                },
            },
            accounts::ScheduleIncrement {
                payer: user,
                counter,
                crank,
                vault: EPHEMERAL_VAULT_ID,
                magic_program: MagicProgram::id(),
                hydra_program: as_pubkey(&hydra_api::ephemeral::ID),
            },
        ),
        "schedule_increment",
    );
    assert_eq!(MagicProgram::id(), MAGIC_PROGRAM_ID);
    // The counter paid exactly the crank's rent, and has nothing left over.
    assert_eq!(
        svm.get_account_for(TransactionTarget::Ephemeral, &counter_address)
            .unwrap()
            .lamports,
        Rent::default().minimum_balance(counter_size)
    );
    let first_run = ephemeral_slot(&svm) + INTERVAL_SLOTS;
    let crank_run = [trigger_ix(crank, user), increment_ix(counter)];

    // Not due yet: Hydra rejects the trigger.
    assert!(try_send_er(&mut svm, &payer, &crank_run).is_err());
    assert_eq!(
        count(&svm, TransactionTarget::Ephemeral, &counter_address),
        0
    );

    for run in 0..ITERATIONS {
        svm.warp_to_slot(first_run + run * INTERVAL_SLOTS);
        // An instruction appended after the crank's own is not the crank's
        // scheduled instruction, so its verification fails.
        assert_eq!(
            try_send_er(
                &mut svm,
                &payer,
                &[
                    crank_run[0].clone(),
                    crank_run[1].clone(),
                    increment_ix(counter)
                ],
            ),
            rejected_by_crank_check(2),
            "appended increment"
        );
        assert_eq!(
            try_send_er(&mut svm, &payer, &crank_run),
            Ok(()),
            "crank run {run}"
        );
        assert_eq!(
            count(&svm, TransactionTarget::Ephemeral, &counter_address),
            run + 1
        );
    }

    // All iterations used: the crank no longer runs.
    svm.warp_to_slot(first_run + ITERATIONS * INTERVAL_SLOTS);
    assert!(try_send_er(&mut svm, &payer, &crank_run).is_err());

    send_ix(
        &mut svm,
        TransactionTarget::Ephemeral,
        &[&payer],
        ix(
            instruction::Undelegate {},
            accounts::UndelegateInput {
                payer: user,
                counter,
                magic_program: MagicProgram::id(),
                magic_context: MAGIC_CONTEXT_ID,
            },
        ),
        "undelegate",
    );
    assert!(!is_delegated(&svm, &counter_address));
    assert_eq!(
        count(&svm, TransactionTarget::Base, &counter_address),
        ITERATIONS
    );
}
