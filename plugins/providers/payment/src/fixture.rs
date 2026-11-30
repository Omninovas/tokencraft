use super::*;

pub(super) const PROVIDER: Provider = Provider {
    id: "fixture",
    label: "Test payment",
    methods: &[],
    webhook: None,
};

struct Fixture;

pub(super) fn load() -> Result<Box<dyn Processor>> {
    Ok(Box::new(Fixture))
}

#[async_trait]
impl Processor for Fixture {
    fn provider(&self) -> &'static Provider {
        &PROVIDER
    }

    fn merchant(&self) -> &str {
        "tokencraft-test"
    }

    async fn create(&self, attempt: Attempt<'_>, mut return_url: Url) -> Result<CheckoutLink> {
        return_url
            .query_pairs_mut()
            .append_pair("fixture_checkout", "true");
        Ok(CheckoutLink {
            order: attempt.id.to_owned(),
            url: return_url,
        })
    }

    async fn readback(
        &self,
        attempt: Attempt<'_>,
        _order: &str,
        payment_hint: Option<&str>,
    ) -> Result<Option<Capture>> {
        let Some(payment) = payment_hint else {
            return Ok(None);
        };
        ensure!(
            payment == format!("fixture-{}", attempt.id),
            "unexpected fixture payment"
        );
        Ok(Some(Capture {
            payment: payment.to_owned(),
            cents: attempt.amount_cents,
        }))
    }

    async fn refund(&self, request: RefundRequest<'_>) -> Result<Refund> {
        Ok(Refund {
            id: format!("refund-{}", request.attempt.id),
            state: RefundState::Refunded,
        })
    }

    async fn event(&self, _headers: &HeaderMap, _body: &[u8]) -> Result<Option<PaymentEvent>> {
        anyhow::bail!("the fixture has no processor webhook");
    }
}
