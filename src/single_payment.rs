//! A standalone MessageBox single-send with an operator fee.
use crate::{
    invalid, key,
    recipient_payment::{
        atomic_beef, check_planned_output, planned_operator_output, planned_recipient_output,
        recipient_action_options,
    },
    validate_outgoing_message, Client, Error, Message, QuoteResponse, SendRequest, SendResponse,
    Transport,
};
use bsv::wallet::interfaces::{
    CreateActionOptions, CreateActionOutput, InternalizeOutput, WalletInterface,
};
use serde::Serialize;

const DESCRIPTION: &str = "MessageBox delivery payment";

pub struct LegacySinglePaymentPlan {
    origin: String,
    operator: String,
    message: Message,
    outputs: Vec<CreateActionOutput>,
    remittances: Vec<InternalizeOutput>,
}

impl LegacySinglePaymentPlan {
    pub fn operator_identity(&self) -> &str {
        &self.operator
    }

    pub fn outputs(&self) -> &[CreateActionOutput] {
        &self.outputs
    }

    pub fn action_description(&self) -> &'static str {
        DESCRIPTION
    }

    pub fn action_options(&self) -> CreateActionOptions {
        recipient_action_options()
    }

    /// Bind the original BEEF to the planned outputs. A wallet can append
    /// change outputs outside the MessageBox remittances.
    pub fn bind(self, tx: Vec<u8>) -> Result<LegacySinglePayment, Error> {
        let beef = atomic_beef(&tx)?;
        for (index, output) in self.outputs.iter().enumerate() {
            check_planned_output(&beef, index, output)?;
        }
        Ok(LegacySinglePayment {
            origin: self.origin,
            operator: self.operator,
            message: self.message,
            payment: Payment {
                tx,
                outputs: self.remittances,
                description: DESCRIPTION,
            },
        })
    }
}

pub struct LegacySinglePayment {
    origin: String,
    operator: String,
    message: Message,
    payment: Payment,
}

#[derive(Serialize)]
struct Payment {
    tx: Vec<u8>,
    outputs: Vec<InternalizeOutput>,
    description: &'static str,
}

impl<T: Transport> Client<T> {
    /// Quote one message with a positive operator fee, with or without a
    /// recipient fee. The caller owns the wallet approval and sender identity.
    /// This method only requests the wallet's public keys.
    pub async fn prepare_legacy_single_payment(
        &self,
        request: &SendRequest,
        maximum_payment: u64,
        wallet: &impl WalletInterface,
        originator: Option<&str>,
    ) -> Result<LegacySinglePaymentPlan, Error> {
        let message = &request.message;
        validate_outgoing_message(message)?;
        let quote_request = self.request(
            "GET",
            "/permissions/quote",
            vec![
                ("recipient", message.recipient.clone()),
                ("messageBox", message.message_box.clone()),
            ],
            None,
        )?;
        let (response, signer) = self.transport.execute_with_identity(quote_request).await?;
        let quote = self.decode::<QuoteResponse>(response)?.quote;
        if quote.delivery_fee == 0
            || quote.delivery_fee > i32::MAX as u32
            || quote.recipient_fee < 0
            || u64::from(quote.delivery_fee) + quote.recipient_fee as u64 > maximum_payment
        {
            return Err(invalid(
                "single payment requires a positive operator fee within the cap",
            ));
        }
        let operator = signer.ok_or_else(|| {
            Error::Protocol("quote has no authenticated operator identity".into())
        })?;
        key(&operator)?;
        let (output, remittance) = planned_operator_output(
            wallet,
            &operator,
            u64::from(quote.delivery_fee),
            "MessageBox server delivery fee",
            originator,
        )
        .await?;
        let mut outputs = vec![output];
        let mut remittances = vec![remittance];
        if quote.recipient_fee > 0 {
            let (_, output, remittance) =
                planned_recipient_output(&message.recipient, quote.recipient_fee as u64, 1).await?;
            outputs.push(output);
            remittances.push(remittance);
        }
        Ok(LegacySinglePaymentPlan {
            origin: self.origin.origin().ascii_serialization(),
            operator,
            message: message.clone(),
            outputs,
            remittances,
        })
    }

    /// Submit the exact bound single message on its quoted origin.
    pub async fn send_legacy_single_payment(
        &self,
        payment: &LegacySinglePayment,
    ) -> Result<SendResponse, Error> {
        if payment.origin != self.origin.origin().ascii_serialization() {
            return Err(invalid("payment belongs to a different origin"));
        }
        self.send_message(
            &payment.message,
            Some(&payment.payment),
            Some(&payment.operator),
        )
        .await
    }
}
