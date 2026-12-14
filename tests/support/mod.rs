use message_box_client::bsv::{
    script::locking_script::LockingScript,
    transaction::{
        beef::{Beef, BEEF_V2},
        transaction::Transaction,
        transaction_input::TransactionInput,
        transaction_output::TransactionOutput,
    },
    wallet::interfaces::CreateActionOutput,
};

pub(super) fn synthetic_atomic_beef(outputs: &[CreateActionOutput]) -> Vec<u8> {
    synthetic_atomic_beef_from(outputs, &[0x51])
}

pub(super) fn synthetic_atomic_beef_from(
    outputs: &[CreateActionOutput],
    previous_script: &[u8],
) -> Vec<u8> {
    let mut ancestor = Transaction::new();
    ancestor.outputs.push(TransactionOutput {
        satoshis: Some(1000),
        locking_script: LockingScript::from_binary(previous_script),
        change: false,
    });
    let mut transaction = Transaction::new();
    transaction.inputs.push(TransactionInput {
        source_transaction: Some(Box::new(ancestor)),
        ..Default::default()
    });
    transaction
        .outputs
        .extend(outputs.iter().map(|output| TransactionOutput {
            satoshis: Some(output.satoshis),
            locking_script: LockingScript::from_binary(output.locking_script.as_ref().unwrap()),
            change: false,
        }));
    let mut beef = Beef::new(BEEF_V2);
    beef.merge_transaction(&transaction).unwrap();
    beef.to_binary_atomic(&transaction.id().unwrap()).unwrap()
}
