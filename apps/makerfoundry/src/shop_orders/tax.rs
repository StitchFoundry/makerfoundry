//! Sales tax on orders from shops (MF-86; the owner's decision of 2026-10-31): on with Stripe Tax
//! (`MF_STRIPE_TAX`), as for designs. MakerFoundry takes the payment, so it's the marketplace
//! that collects the tax, never the shop: the tax goes to MakerFoundry inside the application fee
//! and is outside the shop's share.
//!
//! Unlike designs (taxed by Stripe Checkout and taken back from the seller afterwards), an
//! order's tax is worked out before checkout, from where it ships to (or the shop's address, for
//! pick-up), so the customer sees it on the order before paying
//! (https://docs.stripe.com/api/tax/calculations/create). Once paid, the calculation is recorded
//! as a tax transaction for Stripe's tax reports
//! (https://docs.stripe.com/api/tax/transactions/create_from_calculation), and a refund reverses
//! it in full (https://docs.stripe.com/api/tax/transactions/create_reversal). Stripe charges tax
//! only where MakerFoundry has registered to collect it: elsewhere it's 0.

use serde_json::Value;
use sqlx::PgPool;

use super::contract::Address;
use crate::stripe::Stripe;

fn stripe_id(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix) && id.len() <= 255 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The tax on goods and set-up of `items` cents, and shipping of `shipping`, sent to (or picked
/// up at) `to` → the tax in cents and Stripe's calculation. `Err` is a sentence for the customer.
pub async fn calculate(
    stripe: &Stripe,
    sku: &str,
    items: i64,
    shipping: i64,
    to: &Address,
) -> Result<(i64, String), String> {
    let mut form: Vec<(&str, String)> = vec![
        ("currency", "usd".into()),
        ("line_items[0][amount]", items.to_string()),
        ("line_items[0][reference]", sku.chars().take(40).collect()),
        ("line_items[0][tax_code]", stripe.goods_tax_code.clone()),
        ("line_items[0][tax_behavior]", "exclusive".into()),
        ("customer_details[address][line1]", to.line1.clone()),
        ("customer_details[address][city]", to.city.clone()),
        ("customer_details[address][state]", to.region.clone()),
        ("customer_details[address][postal_code]", to.postcode.clone()),
        ("customer_details[address][country]", to.country.clone()),
        ("customer_details[address_source]", "shipping".into()),
    ];
    if !to.line2.is_empty() {
        form.push(("customer_details[address][line2]", to.line2.clone()));
    }
    if shipping > 0 {
        form.push(("shipping_cost[amount]", shipping.to_string()));
    }
    let calc = stripe.post("/v1/tax/calculations", &form, None).await.map_err(|e| {
        eprintln!("shop orders: tax calculation: {e}");
        "The sales tax couldn't be worked out for that address. Please check it, or try again in a few minutes."
            .to_string()
    })?;
    let id = calc
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| stripe_id(i, "taxcalc_"))
        .ok_or("The sales tax couldn't be worked out just now. Please try again.")?;
    let tax = calc
        .get("tax_amount_exclusive")
        .and_then(Value::as_i64)
        .filter(|t| (0..=items.saturating_add(shipping)).contains(t))
        .ok_or("The sales tax couldn't be worked out just now. Please try again.")?;
    Ok((tax, id.to_string()))
}

/// A paid order's tax recorded with Stripe, once (nothing for an untaxed or refunded order).
pub async fn record(stripe: &Stripe, pool: &PgPool, id: i64) -> Result<(), String> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT ref, tax_calculation FROM mf_shop_orders
         WHERE id = $1 AND paid_at IS NOT NULL AND refunded_at IS NULL AND tax_cents > 0
           AND tax_calculation IS NOT NULL AND tax_transaction IS NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((reference, calculation)) = row else {
        return Ok(());
    };
    let t = stripe
        .post(
            "/v1/tax/transactions/create_from_calculation",
            &[("calculation", calculation), ("reference", reference.clone())],
            Some(&format!("mf-shop-tax-{reference}")),
        )
        .await
        .map_err(|e| e.to_string())?;
    let transaction = t
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| stripe_id(i, "tax_"))
        .ok_or("Stripe gave no tax transaction")?;
    sqlx::query("UPDATE mf_shop_orders SET tax_transaction = $2 WHERE id = $1 AND tax_transaction IS NULL")
        .bind(id)
        .bind(transaction)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// A refunded order's tax transaction reversed in full, once.
pub async fn reverse(stripe: &Stripe, pool: &PgPool, id: i64) -> Result<(), String> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT ref, tax_transaction FROM mf_shop_orders
         WHERE id = $1 AND refunded_at IS NOT NULL AND tax_transaction IS NOT NULL AND tax_reversed_at IS NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((reference, transaction)) = row else {
        return Ok(());
    };
    stripe
        .post(
            "/v1/tax/transactions/create_reversal",
            &[
                ("mode", "full".into()),
                ("original_transaction", transaction),
                ("reference", format!("{reference}-refund")),
            ],
            Some(&format!("mf-shop-tax-back-{reference}")),
        )
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("UPDATE mf_shop_orders SET tax_reversed_at = now() WHERE id = $1 AND tax_reversed_at IS NULL")
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Both, for every order that needs one (the sweep, and after a payment or a refund).
pub async fn settle_all(stripe: &Stripe, pool: &PgPool) -> Result<(), String> {
    let due: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM mf_shop_orders
         WHERE tax_cents > 0 AND paid_at IS NOT NULL
           AND ((tax_transaction IS NULL AND refunded_at IS NULL)
             OR (tax_transaction IS NOT NULL AND refunded_at IS NOT NULL AND tax_reversed_at IS NULL))
         ORDER BY id LIMIT 50",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for id in due {
        let done = async {
            record(stripe, pool, id).await?;
            reverse(stripe, pool, id).await
        };
        if let Err(e) = done.await {
            eprintln!("shop orders: tax of order {id}: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;

    /// The forms posted to the stand-in, as their fields.
    type Seen = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    /// A stand-in for Stripe that answers every calculation with `status` and `answer`.
    async fn stripe(status: StatusCode, answer: Value) -> (Stripe, Seen) {
        let seen = Seen::default();
        let kept = seen.clone();
        let app = axum::Router::new().route(
            "/v1/tax/calculations",
            axum::routing::post(move |axum::Form(form): axum::Form<Vec<(String, String)>>| async move {
                kept.lock().unwrap().push(form);
                (status, axum::Json(answer))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let stripe = Stripe::new(&address, "sk_test_x", Vec::new(), "http://localhost").unwrap();
        (stripe, seen)
    }

    fn to(line2: &str) -> Address {
        Address {
            name: "A Customer".into(),
            line1: "1 Main St".into(),
            line2: line2.into(),
            city: "Albany".into(),
            region: "NY".into(),
            postcode: "12207".into(),
            country: "US".into(),
        }
    }

    /// The tax on $20.00 of goods with $5.00 shipping, when Stripe answers `answer`.
    async fn answered(answer: Value) -> Result<(i64, String), String> {
        let (stripe, _) = stripe(StatusCode::OK, answer).await;
        calculate(&stripe, "SKU-1", 2000, 500, &to("")).await
    }

    #[tokio::test]
    async fn tax_from_nothing_up_to_the_whole_order_is_taken() {
        for tax in [0, 1, 175, 2500] {
            let got = answered(json!({"id": "taxcalc_1", "tax_amount_exclusive": tax})).await;
            assert_eq!(got, Ok((tax, "taxcalc_1".to_string())), "{tax}");
        }
    }

    #[tokio::test]
    async fn an_impossible_or_missing_amount_is_refused() {
        for tax in [
            json!(-1),
            json!(2501),
            json!(i64::MAX),
            json!(u64::MAX),
            json!(1.5),
            json!("175"),
            Value::Null,
        ] {
            let got = answered(json!({"id": "taxcalc_1", "tax_amount_exclusive": tax.clone()})).await;
            assert!(got.is_err(), "{tax}");
        }
        assert!(answered(json!({"id": "taxcalc_1"})).await.is_err());
    }

    #[tokio::test]
    async fn an_id_that_is_not_a_calculation_is_refused() {
        let longest = format!("taxcalc_{}", "a".repeat(255 - "taxcalc_".len()));
        assert!(
            answered(json!({"id": longest, "tax_amount_exclusive": 1}))
                .await
                .is_ok()
        );
        for id in [
            json!(format!("{longest}a")),
            json!(""),
            json!("tax_1"),
            json!("taxcalc_1/../2"),
            json!("taxcalc_1 2"),
            json!(7),
            Value::Null,
        ] {
            let got = answered(json!({"id": id.clone(), "tax_amount_exclusive": 1})).await;
            assert!(got.is_err(), "{id}");
        }
    }

    #[tokio::test]
    async fn stripes_own_error_is_not_shown_to_the_customer() {
        let (stripe, _) = stripe(
            StatusCode::BAD_REQUEST,
            json!({"error": {"message": "internal detail"}}),
        )
        .await;
        let e = calculate(&stripe, "SKU-1", 2000, 500, &to("")).await.unwrap_err();
        assert!(e.starts_with("The sales tax couldn't be worked out"), "{e}");
        assert!(!e.contains("internal detail"), "{e}");
    }

    #[tokio::test]
    async fn the_request_leaves_out_what_is_empty_and_cuts_a_long_reference() {
        let (stripe, seen) = stripe(StatusCode::OK, json!({"id": "taxcalc_1", "tax_amount_exclusive": 0})).await;
        let sku = "é".repeat(41);
        calculate(&stripe, &sku, 2000, 0, &to("")).await.unwrap();
        calculate(&stripe, "SKU-1", 2000, 500, &to("Unit 2")).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        let field = |i: usize, name: &str| seen[i].iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        let line2 = "customer_details[address][line2]";
        assert_eq!(field(0, "line_items[0][reference]"), Some("é".repeat(40).as_str()));
        assert_eq!(field(0, "line_items[0][amount]"), Some("2000"));
        assert_eq!((field(0, "shipping_cost[amount]"), field(0, line2)), (None, None));
        assert_eq!(field(1, "shipping_cost[amount]"), Some("500"));
        assert_eq!(field(1, line2), Some("Unit 2"));
    }
}
