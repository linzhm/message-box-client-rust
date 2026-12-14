//! Explicit, single-authorization BRC-105 transport for the typed MessageBox client.
use crate::{
    invalid, key,
    recipient_payment::{atomic_beef, ANYONE},
    request_payment::{positive_amount, BoundRequestPayment, PaymentChallenge, RequestPaymentPlan},
    signed_http::{FixedAuthHttp, SignedResponse, WireRequest},
    transport::{Request, Response, Transport},
    Client, Error,
};
use async_trait::async_trait;
use bsv::{
    auth::utils::nonce::create_nonce,
    wallet::interfaces::{
        AbortActionArgs, ActionResultStatus, CreateActionArgs, CreateActionOptions,
        CreateActionOutput, WalletInterface,
    },
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaymentTransport {
    Automatic,
    Header,
    Multipart,
}

pub struct RequestChargeAuthorization {
    method: &'static str,
    path: String,
    maximum_satoshis: u64,
    transport: PaymentTransport,
    attempts: u8,
}

impl RequestChargeAuthorization {
    /// Grant at most one HTTP request payment on this exact method and path.
    /// Include any routing prefix in `path`. The transport separately pins the
    /// origin and authenticated server identity.
    pub fn new(
        method: &'static str,
        path: &str,
        maximum_satoshis: u64,
        transport: PaymentTransport,
    ) -> Result<Self, Error> {
        if !matches!(method, "GET" | "POST")
            || !path.starts_with('/')
            || path.contains(['?', '#'])
            || !(1..=9_007_199_254_740_991).contains(&maximum_satoshis)
            || method != "POST" && transport == PaymentTransport::Multipart
        {
            return Err(invalid("invalid request payment authorization"));
        }
        Ok(Self {
            method,
            path: path.to_owned(),
            maximum_satoshis,
            transport,
            attempts: 3,
        })
    }

    /// Limit paid HTTP attempts, including the first. Wallet submission stays single-use.
    pub fn with_payment_attempts(mut self, attempts: u8) -> Result<Self, Error> {
        if !(1..=3).contains(&attempts) {
            return Err(invalid("paid HTTP attempts must be between one and three"));
        }
        self.attempts = attempts;
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestPaymentReceipt {
    pub transaction_id: String,
    pub satoshis_paid: u64,
}

#[derive(Default)]
enum Charge {
    #[default]
    Disabled,
    Ready(RequestChargeAuthorization),
    Started,
    Submitting(String),
    Submitted(Box<Submitted>),
}

struct Submitted {
    transaction_id: String,
    bound: BoundRequestPayment,
    wire: WireRequest,
    receipt: Option<RequestPaymentReceipt>,
}

/// Use through `Client::new` for ordinary typed operations, or call
/// `Transport::execute` with an explicit request. Authentication is independent
/// of spending authorization. One consumed grant can never trigger a second
/// wallet action even if the paid response is lost or challenged again.
pub struct PaidAuthFetch<W> {
    http: FixedAuthHttp,
    wallet: Arc<W>,
    charge: Mutex<Charge>,
    form_list: bool,
}

impl<W: WalletInterface + 'static> PaidAuthFetch<W> {
    pub fn new(origin: &str, operator: &str, wallet: Arc<W>) -> Result<Self, Error> {
        key(operator)?;
        let operator = bsv::primitives::public_key::PublicKey::from_string(operator)
            .map_err(|_| invalid("invalid expected operator"))?
            .to_der_hex();
        // Reuse the typed client's exact origin admission rules.
        let origin = Client::<Self>::parse_origin(origin)?;
        Ok(Self {
            http: FixedAuthHttp::new(origin, operator, Duration::from_secs(30))?,
            wallet,
            charge: Mutex::new(Charge::Disabled),
            form_list: false,
        })
    }

    /// Use URL-encoded fields for list requests on a raw-body-enabled host.
    /// Use JSON for numeric pagination. Message submission always keeps its typed JSON representation.
    pub fn with_form_list(mut self) -> Self {
        self.form_list = true;
        self
    }

    pub fn authorize_once(self, authorization: RequestChargeAuthorization) -> Result<Self, Error> {
        {
            let mut charge = self.charge.lock().map_err(state_error)?;
            if !matches!(*charge, Charge::Disabled) {
                return Err(invalid(
                    "request payment authorization is already configured or consumed",
                ));
            }
            *charge = Charge::Ready(authorization);
        }
        Ok(self)
    }

    pub fn receipt(&self) -> Result<Option<RequestPaymentReceipt>, Error> {
        let charge = self.charge.lock().map_err(state_error)?;
        Ok(match &*charge {
            Charge::Submitted(payment) => payment.receipt.clone(),
            _ => None,
        })
    }

    /// Explicit reconciliation with the precise submitted authorization.
    /// Sends only the saved bytes and never calls a spending wallet method.
    pub async fn repeat_submitted(&self) -> Result<Response, Error> {
        let wire = match &*self.charge.lock().map_err(state_error)? {
            Charge::Submitted(payment) => payment.wire.clone(),
            Charge::Submitting(transaction_id) => {
                return Err(Error::RequestPaymentOutcomeUnknown {
                    transaction_id: transaction_id.clone(),
                })
            }
            _ => return Err(invalid("no submitted request payment to retry")),
        };
        let response = self.http.request(self.wallet.clone(), wire).await?;
        if response.response.status != 409
            || response.header("x-bsv-payment-satoshis-paid").is_some()
        {
            self.record_receipt(&response)?;
        }
        Ok(response.response)
    }

    async fn fetch(&self, mut request: Request) -> Result<Response, Error> {
        let form = self.form_list
            && request.method == "POST"
            && request.url.path().ends_with("/listMessages");
        if form {
            let list: crate::ListRequest =
                serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                    .map_err(|_| invalid("invalid list fields"))?;
            let mut fields = url::form_urlencoded::Serializer::new(String::new());
            fields.append_pair("messageBox", &list.message_box);
            if let Some(id) = list.message_id {
                fields.append_pair("messageId", &id);
            }
            if list.limit.is_some() || list.offset.is_some() {
                return Err(invalid("pagination requires numeric JSON fields"));
            }
            request.body = Some(fields.finish().into_bytes());
        }
        let mut inquiry = WireRequest::json(request.clone());
        if form {
            inquiry.headers = vec![("content-type", FORM.into())];
        }
        let initial = self.http.request(self.wallet.clone(), inquiry).await?;
        if initial.response.status != 402 {
            return Ok(initial.response);
        }
        let challenge = PaymentChallenge {
            status: initial.response.status,
            authenticated_operator: self.http.operator(),
            version: initial.header("x-bsv-payment-version").unwrap_or_default(),
            satoshis_required: initial
                .header("x-bsv-payment-satoshis-required")
                .unwrap_or_default(),
            derivation_prefix: initial
                .header("x-bsv-payment-derivation-prefix")
                .unwrap_or_default(),
            transports: initial.header("x-bsv-payment-transports"),
        };
        let Some((cap, transport, attempts)) = ({
            let mut state = self.charge.lock().map_err(state_error)?;
            match &*state {
                Charge::Ready(grant)
                    if request.method == grant.method && request.url.path() == grant.path =>
                {
                    match challenge.options_for(
                        &request,
                        self.http.operator(),
                        grant.maximum_satoshis,
                    ) {
                        Ok((_, multipart))
                            if grant.transport != PaymentTransport::Multipart || multipart =>
                        {
                            if carries_legacy_operator_fee(&request) {
                                return Err(invalid(
                                    "request pricing and a legacy operator fee cannot be combined",
                                ));
                            }
                            let settings =
                                (grant.maximum_satoshis, grant.transport, grant.attempts);
                            *state = Charge::Started;
                            Some(settings)
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }) else {
            return Ok(initial.response);
        };
        let suffix = create_nonce(self.wallet.as_ref())
            .await
            .map_err(wallet_error)?;
        let plan = RequestPaymentPlan::prepare(
            request,
            challenge,
            self.http.operator(),
            cap,
            &suffix,
            self.wallet.as_ref(),
            None,
        )
        .await?;
        let mut options = plan.action_options();
        options.known_txids = known_txids(initial.header("x-bsv-payment-known-txids"));
        let prepared = self
            .wallet
            .create_action(
                action_args(
                    plan.action_description(),
                    options,
                    Some(vec![plan.output().clone()]),
                ),
                None,
            )
            .await
            .map_err(wallet_error)?;
        let validate = || -> Result<_, Error> {
            if prepared.signable_transaction.is_some() {
                return Err(invalid(
                    "wallet returned a payment that still requires signing",
                ));
            }
            let tx = prepared
                .tx
                .as_deref()
                .ok_or_else(|| invalid("wallet did not prepare Atomic BEEF"))?;
            let transaction_id = atomic_beef(tx)?
                .atomic_txid
                .ok_or_else(|| invalid("wallet omitted the Atomic BEEF subject"))?;
            if prepared
                .txid
                .as_ref()
                .is_some_and(|reported| reported != &transaction_id)
            {
                return Err(invalid(
                    "wallet prepared transaction id differs from its Atomic BEEF",
                ));
            }
            let bound = plan.bind(tx)?;
            let wire = payment_wire(&bound, transport, form)?;
            Ok((transaction_id, bound, wire))
        };
        let (transaction_id, bound, wire) = match validate() {
            Ok(verified) => verified,
            Err(error) => {
                if let Some(signable) = prepared.signable_transaction {
                    let aborted = self
                        .wallet
                        .abort_action(
                            AbortActionArgs {
                                reference: signable.reference,
                            },
                            None,
                        )
                        .await
                        .map_err(wallet_error)?;
                    if !aborted.aborted {
                        return Err(Error::Wallet(
                            "wallet did not release the payment reservation".into(),
                        ));
                    }
                }
                return Err(error);
            }
        };
        // Preserve the subject through an uncertain submission. Bytes cannot
        // be resent while submission is still in progress or its result is unknown.
        *self.charge.lock().map_err(state_error)? = Charge::Submitting(transaction_id.clone());
        let reconcile = || Error::RequestPaymentOutcomeUnknown {
            transaction_id: transaction_id.clone(),
        };
        let sent = self
            .wallet
            .create_action(
                action_args(
                    "Submit prepared HTTP payment",
                    CreateActionOptions {
                        send_with: Some(vec![transaction_id.clone()]),
                        accept_delayed_broadcast: Some(false).into(),
                        ..Default::default()
                    },
                    None,
                ),
                None,
            )
            .await
            .map_err(|_| reconcile())?;
        if !matches!(sent.send_with_results.as_deref(), Some([result]) if result.txid == transaction_id && result.status == ActionResultStatus::Unproven)
        {
            return Err(reconcile());
        }
        *self.charge.lock().map_err(state_error)? = Charge::Submitted(Box::new(Submitted {
            transaction_id: transaction_id.clone(),
            bound,
            wire: wire.clone(),
            receipt: None,
        }));
        // Only repeat the saved HTTP request, outside wallet submission.
        // Each exchange independently authenticates the same pinned peer.
        for attempt in 1..=attempts {
            match self.http.request(self.wallet.clone(), wire.clone()).await {
                Ok(response) if response.response.status == 402 => {
                    if response.header("x-bsv-payment-satoshis-paid").is_some()
                        || [
                            "version",
                            "derivation-prefix",
                            "satoshis-required",
                            "transports",
                        ]
                        .iter()
                        .any(|suffix| {
                            let name = format!("x-bsv-payment-{suffix}");
                            response.header(&name) != initial.header(&name)
                        })
                    {
                        return Err(reconcile());
                    }
                }
                Ok(response) => {
                    self.record_receipt(&response)?;
                    return Ok(response.response);
                }
                Err(Error::Timeout) if attempt < attempts => {
                    tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt))).await;
                }
                Err(_) => return Err(reconcile()),
            }
        }
        Err(reconcile())
    }

    fn record_receipt(&self, response: &SignedResponse) -> Result<(), Error> {
        let mut charge = self.charge.lock().map_err(state_error)?;
        let Charge::Submitted(payment) = &mut *charge else {
            return Err(invalid("request payment state unavailable"));
        };
        let unknown = || Error::RequestPaymentOutcomeUnknown {
            transaction_id: payment.transaction_id.clone(),
        };
        let paid = response
            .header("x-bsv-payment-satoshis-paid")
            .ok_or_else(unknown)?;
        payment
            .bound
            .validate_receipt(self.http.operator(), paid)
            .map_err(|_| unknown())?;
        payment.receipt = Some(RequestPaymentReceipt {
            transaction_id: payment.transaction_id.clone(),
            satoshis_paid: positive_amount(paid).ok_or_else(unknown)?,
        });
        Ok(())
    }
}

#[async_trait]
impl<W: WalletInterface + 'static> Transport for PaidAuthFetch<W> {
    async fn execute(&self, request: Request) -> Result<Response, Error> {
        self.fetch(request).await
    }

    async fn execute_with_identity(
        &self,
        request: Request,
    ) -> Result<(Response, Option<String>), Error> {
        Ok((
            self.fetch(request).await?,
            Some(self.http.operator().to_owned()),
        ))
    }
}

impl<W: WalletInterface + 'static> Client<PaidAuthFetch<W>> {
    pub fn request_payment_receipt(&self) -> Result<Option<RequestPaymentReceipt>, Error> {
        self.transport.receipt()
    }

    pub async fn repeat_submitted_request(&self) -> Result<Response, Error> {
        self.transport.repeat_submitted().await
    }
}

fn action_args(
    description: &str,
    options: CreateActionOptions,
    outputs: Option<Vec<CreateActionOutput>>,
) -> CreateActionArgs {
    CreateActionArgs {
        description: description.into(),
        options: Some(options),
        outputs,
        input_beef: None,
        inputs: None,
        lock_time: None,
        version: None,
        labels: None,
        reference: None,
    }
}

fn carries_legacy_operator_fee(request: &Request) -> bool {
    if request.method != "POST" || !request.url.path().ends_with("/sendMessage") {
        return false;
    }
    request
        .body
        .as_deref()
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
        .is_some_and(|body| {
            body["payment"]["outputs"]
                .as_array()
                .is_some_and(|outputs| {
                    outputs.iter().any(|output| {
                        output["protocol"] == "wallet payment"
                            && output["paymentRemittance"]["senderIdentityKey"]
                                .as_str()
                                .is_some_and(|sender| !sender.eq_ignore_ascii_case(ANYONE))
                    })
                })
        })
}

fn payment_wire(
    bound: &BoundRequestPayment,
    selected: PaymentTransport,
    form: bool,
) -> Result<WireRequest, Error> {
    let (name, value) = bound.header();
    if selected == PaymentTransport::Multipart
        || selected == PaymentTransport::Automatic && value.len() > 8192
    {
        let multipart = if form {
            bound.multipart_with_type(FORM)?
        } else {
            bound.multipart()?
        };
        let mut request = multipart.request.clone();
        request.body = Some(multipart.body);
        return Ok(WireRequest {
            request,
            headers: vec![("content-type", multipart.content_type)],
        });
    }
    if value.len() > 8192 {
        return Err(invalid("request payment exceeds header transport limit"));
    }
    let mut wire = WireRequest::json(bound.request().clone());
    if form {
        wire.headers = vec![("content-type", FORM.into())];
    }
    wire.headers.push((name, value.to_owned()));
    Ok(wire)
}

fn wallet_error(_: impl std::fmt::Display) -> Error {
    Error::Wallet("request payment wallet operation failed".into())
}

fn state_error<T>(_: std::sync::PoisonError<T>) -> Error {
    invalid("request payment state unavailable")
}

const FORM: &str = "application/x-www-form-urlencoded";

fn known_txids(header: Option<&str>) -> Option<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    let values: Vec<_> = header?
        .split(',')
        .map(str::trim)
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .filter(|v| seen.insert(v.clone()))
        .take(256)
        .collect();
    (!values.is_empty()).then_some(values)
}

#[cfg(test)]
mod tests {
    #[test]
    fn hints_follow_sdk_order_and_limit() {
        let input = (0..260)
            .map(|i| format!("{i:064X}"))
            .collect::<Vec<_>>()
            .join(",");
        let ids = super::known_txids(Some(&input)).unwrap();
        assert_eq!(ids.len(), 256);
        assert_eq!(ids[255], format!("{:064x}", 255));
        assert_eq!(super::known_txids(Some("invalid,")), None);
    }
}
