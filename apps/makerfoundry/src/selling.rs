//! Selling (MF-4): a seller sets up payouts with Stripe (an Express account, paid monthly), gives
//! a design a price, and buyers pay on Stripe's checkout page. A sale is delivered (the buyer may
//! download) only once Stripe confirms the payment, by a signed webhook or by asking Stripe when
//! the buyer comes back. Every sale and refund is written to the ledger (`mf_ledger`) in cents:
//! the seller's share, MakerFoundry's 10% fee and the card fee (`money::split`).
//!
//! Sales tax (MF-24, on with `MF_STRIPE_TAX`): Stripe Tax adds it at checkout, from the buyer's
//! address; MakerFoundry is the marketplace and liable for it
//! (https://docs.stripe.com/tax/tax-for-marketplaces), so it's MakerFoundry's (`tax` rows), never
//! the seller's. A destination charge moves the whole payment, tax included, to the seller's Stripe
//! account, so the tax is taken back with a transfer reversal once the sale is paid
//! (`withhold_tax`), and a taxed sale's refund takes the price back from the seller before
//! refunding the buyer everything they paid.
//!
//! Pages: `/account/selling` (setting up), `/account/sales` (a seller's sales), `/library` (a
//! buyer's purchases), `/admin/orders` (refunds). Stripe's webhook: `/stripe/webhook`.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::AppState;
use crate::accounts::{User, current_user, forbidden, private, same_origin};
use crate::designs;
use crate::limits;
use crate::listings::slug;
use crate::money::{self, dollars, split};
use crate::pages::escape;
use crate::stripe::Stripe;

/// The label on MakerFoundry's checkouts (`metadata[app]`): the Stripe account may also take
/// StitchFoundry's payments, whose events reach this webhook too.
pub const APP: &str = "makerfoundry";

/// The ledger's account for MakerFoundry itself.
pub const MAKERFOUNDRY: i64 = 0;

/// A seller's Stripe account, as Stripe last described it.
#[derive(Debug, Clone)]
pub struct Seller {
    pub stripe_account: String,
    pub details_submitted: bool,
    pub charges_enabled: bool,
    pub payouts_enabled: bool,
    /// Why Stripe has paused the account (`requirements.disabled_reason`, issue #91); empty if not.
    pub disabled_reason: String,
}

/// Stripe's `requirements.disabled_reason` (https://docs.stripe.com/api/accounts/object) in words
/// for the seller and the admins; empty for none.
pub fn disabled_words(reason: &str) -> &'static str {
    match reason {
        "" => "",
        "requirements.past_due" => "Stripe needs more information from you before you can be paid.",
        "requirements.pending_verification" => "Stripe is checking the information you gave.",
        "under_review" => "Stripe is reviewing the account.",
        "platform_paused" => "MakerFoundry has paused payments to this account.",
        r if r.starts_with("rejected") || r == "listed" => {
            "Stripe has closed this account. Please contact MakerFoundry."
        }
        _ => "Stripe has paused this account.",
    }
}

pub async fn seller(pool: &PgPool, account_id: i64) -> Option<Seller> {
    sqlx::query_as::<_, (String, bool, bool, bool, String)>(
        "SELECT stripe_account, details_submitted, charges_enabled, payouts_enabled, disabled_reason FROM mf_sellers WHERE account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .map(
        |(stripe_account, details_submitted, charges_enabled, payouts_enabled, disabled_reason)| Seller {
            stripe_account,
            details_submitted,
            charges_enabled,
            payouts_enabled,
            disabled_reason,
        },
    )
}

/// Whether `account_id` can sell now: selling is switched on, they may publish, and Stripe says
/// their account can take payments.
pub async fn can_sell(state: &AppState, pool: &PgPool, account_id: i64) -> bool {
    state.stripe.is_some()
        && state.publishers.allows(account_id)
        && seller(pool, account_id).await.is_some_and(|s| s.charges_enabled)
}

/// Whether `buyer` has paid for `design` (and not been refunded).
pub async fn bought(pool: &PgPool, buyer: i64, design: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM mf_orders WHERE buyer_account = $1 AND design_id = $2 AND status = 'paid'",
    )
    .bind(buyer)
    .bind(design)
    .fetch_one(pool)
    .await
    .is_ok_and(|n| n > 0)
}

/// Whether design `id` has ever been paid for (a design people bought isn't deleted, so they keep
/// their download).
pub async fn has_sales(pool: &PgPool, id: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM mf_orders WHERE design_id = $1 AND status IN ('paid', 'refunded', 'disputed', 'chargeback')",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_or(true, |n| n > 0)
}

/// How long a Stripe checkout page lasts.
const CHECKOUT_SECS: i64 = 2 * 3600;

/// Orders never paid for, a day on (long after their checkout page has gone), expire. Run every
/// few minutes; → how many.
pub async fn expire_orders(pool: &PgPool) -> Result<u64, sqlx::Error> {
    // a refund or dispute held 90 days names no order of ours (the Stripe account is shared: #226)
    sqlx::query("DELETE FROM mf_stripe_held WHERE received_at < now() - interval '90 days'")
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE mf_orders SET status = 'expired' WHERE status = 'pending' AND created_at < now() - interval '1 day'",
    )
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Before design `id` is deleted: every checkout for it that could still be paid is closed, so
/// nobody pays for a design that's gone. An open checkout is expired at Stripe
/// (https://docs.stripe.com/api/checkout/sessions/expire) and its order with it; a deletion
/// waits while a payment is still on its way (a bank debit, or a payment not yet confirmed
/// here), and when Stripe can't be asked. `Err` says why, for the maker.
pub async fn close_checkouts(state: &AppState, pool: &PgPool, design: i64) -> Result<(), &'static str> {
    const LATER: &str = "Someone is buying this design and Stripe can't be reached just now to stop it. Please try again in a few minutes.";
    const PAYING: &str = "Someone has paid for this design and the payment is still being confirmed. It can be deleted once that's done; if it's confirmed, it's kept for their download.";
    close_open(state, pool, design, None).await.map_err(|e| match e {
        Closing::Later => LATER,
        Closing::Paying => PAYING,
    })
}

/// Why open checkouts couldn't all be closed.
enum Closing {
    /// Stripe (or the database) can't be asked just now.
    Later,
    /// One is paid at Stripe, or a delayed payment is on its way, and not yet confirmed here.
    Paying,
}

/// Every checkout for design `design` that could still be paid (only `buyer`'s, when given) is
/// closed at Stripe, and its order with it (`close_checkouts`).
async fn close_open(state: &AppState, pool: &PgPool, design: i64, buyer: Option<i64>) -> Result<(), Closing> {
    const LATER: Closing = Closing::Later;
    // (a bank debit can take a couple of weeks to succeed; older checkouts can't be paid)
    let open: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, stripe_session FROM mf_orders
         WHERE design_id = $1 AND status IN ('pending', 'expired') AND stripe_session IS NOT NULL
           AND created_at > now() - interval '30 days' AND ($2::bigint IS NULL OR buyer_account = $2)
         ORDER BY id LIMIT 100",
    )
    .bind(design)
    .bind(buyer)
    .fetch_all(pool)
    .await
    .map_err(|_| LATER)?;
    if open.is_empty() {
        return Ok(());
    }
    let Some(stripe) = state.stripe.as_ref() else {
        return Err(LATER);
    };
    for (order, sid) in open {
        if !is_stripe_id(&sid, "cs_") {
            continue;
        }
        let s = match stripe.get(&format!("/v1/checkout/sessions/{sid}")).await {
            Ok(s) => s,
            // (a checkout Stripe has no record of can't be paid)
            Err(e) if e.0.starts_with("Stripe refused (404") => Value::Null,
            Err(_) => return Err(LATER),
        };
        match s.get("status").and_then(Value::as_str) {
            None if s.is_null() => {}
            Some("open") => {
                stripe
                    .post(&format!("/v1/checkout/sessions/{sid}/expire"), &[], None)
                    .await
                    .map_err(|e| {
                        eprintln!("selling: expiring checkout {sid} of order {order}: {e}");
                        LATER
                    })?;
            }
            Some("expired") => {}
            // complete: paid (not yet confirmed here) or a delayed payment on its way
            _ => return Err(Closing::Paying),
        }
        sqlx::query("UPDATE mf_orders SET status = 'expired' WHERE id = $1 AND status = 'pending'")
            .bind(order)
            .execute(pool)
            .await
            .map_err(|_| LATER)?;
    }
    Ok(())
}

/// `close_checkouts` for every design of `account` that its data deletion (`data::erase`) would
/// delete: those nobody has bought.
pub async fn close_account_checkouts(state: &AppState, pool: &PgPool, account: i64) -> Result<(), &'static str> {
    let designs: Vec<i64> = sqlx::query_scalar(
        "SELECT d.id FROM mf_designs d WHERE d.account_id = $1
           AND EXISTS (SELECT 1 FROM mf_orders o WHERE o.design_id = d.id AND o.status IN ('pending', 'expired'))
           AND NOT EXISTS (SELECT 1 FROM mf_orders o WHERE o.design_id = d.id AND o.status IN ('paid', 'refunded', 'disputed', 'chargeback'))",
    )
    .bind(account)
    .fetch_all(pool)
    .await
    .map_err(|_| "Your data couldn't be deleted just now. Nothing was changed. Please try again.")?;
    for id in designs {
        close_checkouts(state, pool, id).await.map_err(|_| {
            "Someone is buying one of your designs and it can't be stopped just now (or their payment is still being confirmed). Nothing was changed. Please try again later."
        })?;
    }
    Ok(())
}

pub(crate) fn is_stripe_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty() && rest.len() < 200 && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn problem_page(title: &str, message: &str) -> Response {
    private(
        &format!("{title} · MakerFoundry"),
        &format!(
            r#"<section class="form"><h1>{}</h1><p class="lead">{message}</p></section>"#,
            escape(title)
        ),
        true,
    )
}

// ---------------------------------------------------------------- setting up payouts

fn selling_html(state: &AppState, s: Option<&Seller>, allowed: bool) -> String {
    let example = split(500).map_or(String::new(), |x| {
        format!(
            "For a {price} design: MakerFoundry's fee {fee}, the card fee {card}, and you get {you}.",
            price = dollars(x.price),
            fee = dollars(x.fee),
            card = dollars(x.processing),
            you = dollars(x.seller),
        )
    });
    let delay = state
        .stripe
        .as_ref()
        .map_or(crate::stripe::DEFAULT_PAYOUT_DELAY_DAYS, |s| s.payout_delay_days);
    let terms = format!(
        r#"<p>MakerFoundry keeps 10% of each sale, and the card fee (2.9% + 30¢) comes out of your share too. {example}</p>
<p>Payments go through Stripe, which pays you once a month into your bank account (each sale's money is held {delay} days first, for refunds and disputes). Stripe asks who you are and where to pay you; MakerFoundry never sees your bank or card details.</p>"#
    );
    let state_html = if state.stripe.is_none() {
        r#"<p class="problem">Selling isn't switched on yet. Free designs can be shared now.</p>"#.to_string()
    } else if !allowed {
        r#"<p class="problem">Selling opens when MakerFoundry launches.</p>"#.to_string()
    } else {
        let paused = s.map_or(String::new(), |s| match disabled_words(&s.disabled_reason) {
            "" => String::new(),
            words => format!(
                r#"<p class="problem">{words} <span class="muted">(Stripe: {})</span></p>"#,
                escape(&s.disabled_reason)
            ),
        });
        let html = match s {
            None => format!(
                r#"<form method="post" action="/account/selling/start"><button type="submit">Set up payouts with Stripe</button></form>{agree}"#,
                agree = if state.launched {
                    r#"<p class="muted">By setting up payouts you agree to the <a href="/seller-terms">Seller Terms</a>.</p>"#
                } else {
                    ""
                }
            ),
            Some(s) if !s.charges_enabled => format!(
                r#"<p class="problem">{why}</p><form method="post" action="/account/selling/start"><button type="submit">Carry on with Stripe</button></form>"#,
                why = if s.details_submitted {
                    "Stripe is checking your details, or needs something more. You can sell once it's done."
                } else {
                    "Your Stripe set-up isn't finished yet."
                }
            ),
            Some(s) => format!(
                r#"<p><strong>You can sell.</strong> Give a design a price in its details.{payouts}</p>
<p><a href="/account/sales">Your sales</a></p>
<form method="post" action="/account/selling/dashboard"><button type="submit" class="secondary">Your payouts on Stripe</button></form>"#,
                payouts = if s.payouts_enabled {
                    ""
                } else {
                    " Stripe needs something more before it can pay you: see your payouts on Stripe."
                }
            ),
        };
        format!("{paused}{html}")
    };
    format!(
        r#"<section class="form"><h1>Selling</h1>{terms}{state_html}<p><a href="/account">Your account</a></p></section>"#
    )
}

pub async fn selling_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    let s = seller(pool, user.account_id).await;
    let banner = terms_banner(&state, pool, user.account_id, "selling").await;
    private(
        "Selling · MakerFoundry",
        &format!(
            "{banner}{}",
            selling_html(&state, s.as_ref(), state.publishers.allows(user.account_id))
        ),
        true,
    )
}

/// The seller's Stripe account (made the first time), then Stripe's set-up pages.
pub async fn start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    let Some(stripe) = state.stripe.as_ref() else {
        return Redirect::to("/account/selling").into_response();
    };
    if !state.publishers.allows(user.account_id) {
        return Redirect::to("/account/selling").into_response();
    }
    if state.launched {
        crate::legal::agree(pool, user.account_id, &[&crate::legal::SELLER_TERMS]).await;
    }
    let account = match seller(pool, user.account_id).await {
        Some(s) => s.stripe_account,
        None => match new_account(stripe, pool, user.account_id).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("selling: account for {}: {e}", user.account_id);
                return problem_page(
                    "Selling",
                    "Stripe can't be reached just now. Please try again in a few minutes.",
                );
            }
        },
    };
    let link = stripe
        .post(
            "/v1/account_links",
            &[
                ("account", account),
                ("type", "account_onboarding".into()),
                ("refresh_url", format!("{}/account/selling", stripe.public_url)),
                ("return_url", format!("{}/account/selling/return", stripe.public_url)),
            ],
            None,
        )
        .await;
    match link.as_ref().ok().and_then(|v| v.get("url")).and_then(Value::as_str) {
        Some(url) if url.starts_with("https://") => Redirect::to(url).into_response(),
        _ => {
            if let Err(e) = link {
                eprintln!("selling: link for {}: {e}", user.account_id);
            }
            problem_page(
                "Selling",
                "Stripe can't be reached just now. Please try again in a few minutes.",
            )
        }
    }
}

async fn new_account(stripe: &Stripe, pool: &PgPool, account_id: i64) -> Result<String, String> {
    let v = stripe
        .post(
            "/v1/accounts",
            &[
                ("type", "express".into()),
                ("country", "US".into()),
                ("capabilities[card_payments][requested]", "true".into()),
                ("capabilities[transfers][requested]", "true".into()),
                (
                    "business_profile[product_description]",
                    "Embroidery and laser-cut design files sold on MakerFoundry".into(),
                ),
                ("settings[payouts][schedule][interval]", "monthly".into()),
                ("settings[payouts][schedule][monthly_anchor]", "1".into()),
                // held before payout, for refunds and disputes (issue #91)
                (
                    "settings[payouts][schedule][delay_days]",
                    stripe.payout_delay_days.to_string(),
                ),
                ("metadata[makerfoundry_account]", account_id.to_string()),
            ],
            // one Stripe account per seller, even if the button is pressed twice at once
            Some(&format!("mf-seller-{account_id}")),
        )
        .await
        .map_err(|e| e.to_string())?;
    let id = v.get("id").and_then(Value::as_str).unwrap_or("");
    if !is_stripe_id(id, "acct_") {
        return Err("Stripe's answer has no account".into());
    }
    sqlx::query(
        "INSERT INTO mf_sellers (account_id, stripe_account, payout_delay_days) VALUES ($1, $2, $3) ON CONFLICT (account_id) DO NOTHING",
    )
    .bind(account_id)
    .bind(id)
    .bind(i32::try_from(stripe.payout_delay_days).unwrap_or(i32::MAX))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    seller(pool, account_id)
        .await
        .map(|s| s.stripe_account)
        .ok_or_else(|| "the seller wasn't kept".into())
}

/// Stripe's description of an account (`GET /v1/accounts/<id>` or `account.updated`) as it was at
/// `at` (Unix seconds: the event's `created`, or now) kept, unless what's kept is newer: Stripe
/// doesn't send events in order (https://docs.stripe.com/webhooks#event-ordering; issue #91).
async fn save_status(conn: &mut PgConnection, account: &Value, at: i64) -> Result<(), sqlx::Error> {
    let flag = |k: &str| account.get(k).and_then(Value::as_bool).unwrap_or(false);
    let reason: String = account
        .pointer("/requirements/disabled_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(100)
        .collect();
    sqlx::query(
        "UPDATE mf_sellers SET details_submitted = $2, charges_enabled = $3, payouts_enabled = $4,
                disabled_reason = $5, stripe_event_at = $6
         WHERE stripe_account = $1 AND (stripe_event_at IS NULL OR stripe_event_at <= $6)",
    )
    .bind(account.get("id").and_then(Value::as_str).unwrap_or(""))
    .bind(flag("details_submitted"))
    .bind(flag("charges_enabled"))
    .bind(flag("payouts_enabled"))
    .bind(reason)
    .bind(at)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Back from Stripe's set-up pages: ask Stripe how it went.
pub async fn returned(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (Some(user), Some(pool), Some(stripe)) = (
        current_user(&state, &headers).await,
        state.db.as_ref(),
        state.stripe.as_ref(),
    ) else {
        return Redirect::to("/account/selling").into_response();
    };
    if let Some(s) = seller(pool, user.account_id).await
        && is_stripe_id(&s.stripe_account, "acct_")
    {
        match stripe.get(&format!("/v1/accounts/{}", s.stripe_account)).await {
            Ok(v) => {
                if let Ok(mut conn) = pool.acquire().await
                    && let Err(e) = save_status(&mut conn, &v, now_secs()).await
                {
                    eprintln!("selling: status: {e}");
                }
            }
            Err(e) => eprintln!("selling: status for {}: {e}", user.account_id),
        }
    }
    Redirect::to("/account/selling").into_response()
}

/// The seller's Stripe Express dashboard (payouts, bank details), by a one-time link.
pub async fn dashboard(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (Some(user), Some(pool), Some(stripe)) = (
        current_user(&state, &headers).await,
        state.db.as_ref(),
        state.stripe.as_ref(),
    ) else {
        return Redirect::to("/account/selling").into_response();
    };
    let Some(s) = seller(pool, user.account_id)
        .await
        .filter(|s| is_stripe_id(&s.stripe_account, "acct_"))
    else {
        return Redirect::to("/account/selling").into_response();
    };
    match stripe
        .post(&format!("/v1/accounts/{}/login_links", s.stripe_account), &[], None)
        .await
    {
        Ok(v) => match v.get("url").and_then(Value::as_str) {
            Some(url) if url.starts_with("https://") => Redirect::to(url).into_response(),
            _ => problem_page(
                "Selling",
                "Stripe can't be reached just now. Please try again in a few minutes.",
            ),
        },
        Err(e) => {
            eprintln!("selling: dashboard for {}: {e}", user.account_id);
            problem_page(
                "Selling",
                "Stripe can't be reached just now. Please try again in a few minutes.",
            )
        }
    }
}

// ---------------------------------------------------------------- Seller Terms re-acceptance

/// What a buyer is told when the seller hasn't accepted the current Seller Terms: no seller details.
const NOT_AVAILABLE: &str = "This design isn't available to buy right now.";

/// Whether `seller` may take new paid sales as far as the Seller Terms go: always before launch
/// (nothing is recorded yet), after it only on the current version.
async fn seller_accepted(state: &AppState, pool: &PgPool, seller: i64) -> bool {
    !state.launched || crate::legal::accepted_current(pool, seller, &crate::legal::SELLER_TERMS).await
}

/// The banner and accept form shown to a seller on an old version of the Seller Terms; empty
/// otherwise. `from` is where the form returns to: `selling` or `sales`.
async fn terms_banner(state: &AppState, pool: &PgPool, account: i64, from: &str) -> String {
    if seller(pool, account).await.is_none() || seller_accepted(state, pool, account).await {
        return String::new();
    }
    format!(
        r#"<section class="form"><p class="problem">The Seller Terms have changed. Accept the new version to take paid sales again.</p>
<p><a href="/seller-terms">Read the Seller Terms</a></p>
<form method="post" action="/account/selling/accept-terms"><input type="hidden" name="from" value="{from}"><p><label><input type="checkbox" name="agree" value="yes" required> I accept the new Seller Terms.</label></p><button type="submit">Accept</button></form></section>"#
    )
}

#[derive(Deserialize)]
pub struct Accept {
    #[serde(default)]
    agree: String,
    #[serde(default)]
    from: String,
}

/// A seller accepts the current Seller Terms (same-origin form, signed in, has a seller account).
pub async fn accept_terms(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Form(f): axum::Form<Accept>,
) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    if seller(pool, user.account_id).await.is_none() {
        return forbidden();
    }
    if f.agree != "yes" {
        return problem_page("Seller Terms", "Tick the box to accept the Seller Terms.");
    }
    crate::legal::agree(pool, user.account_id, &[&crate::legal::SELLER_TERMS]).await;
    Redirect::to(if f.from == "sales" {
        "/account/sales"
    } else {
        "/account/selling"
    })
    .into_response()
}

// ---------------------------------------------------------------- buying

/// A buyer starts paying for design `id`: an order is made with its amounts fixed, then Stripe's
/// checkout page takes the payment.
pub async fn buy(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    let back = Redirect::to(&format!("/d/{id}")).into_response();
    let Some(stripe) = state.stripe.as_ref() else {
        return back;
    };
    let d = match designs::design(pool, id).await {
        Ok(Some(d)) if d.status == "published" && d.price_cents > 0 && d.account_id != user.account_id => d,
        _ => return back,
    };
    if bought(pool, user.account_id, id).await {
        return Redirect::to("/library").into_response();
    }
    // a seller who hasn't accepted the current Seller Terms takes no new paid sales (issue #96);
    // nothing is made and Stripe isn't called
    if !seller_accepted(&state, pool, d.account_id).await {
        return problem_page("Buy a design", NOT_AVAILABLE);
    }
    if !state.limits.allow(limits::CHECKOUT, &user.account_id.to_string()) {
        return problem_page(
            "Buy a design",
            "You've started a lot of purchases in the last hour. Please wait a while and try again.",
        );
    }
    // one Buy at a time per buyer and design (issue #118): two at once (a double-click, two tabs)
    // would each find no checkout to close and each make one, both payable
    let mut lock = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            eprintln!("selling: buy lock for {id}: {e}");
            return problem_page(
                "Buy a design",
                "Your purchase couldn't be started just now. Please try again.",
            );
        }
    };
    let locked: Result<bool, _> = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(buy_lock_key(user.account_id, id))
        .fetch_one(&mut *lock)
        .await;
    let response = match locked {
        Ok(true) => buy_locked(&state, pool, stripe, &user, id, &d).await,
        Ok(false) => problem_page(
            "Buy a design",
            "Your purchase of this design is already being started (in another tab, or the button was pressed twice). Please wait a moment and check your library or try again.",
        ),
        Err(e) => {
            eprintln!("selling: buy lock for {id}: {e}");
            problem_page(
                "Buy a design",
                "Your purchase couldn't be started just now. Please try again.",
            )
        }
    };
    // (rolled back now, not when the connection is next used, so the lock is let go at once)
    if let Err(e) = lock.rollback().await {
        eprintln!("selling: buy lock for {id}: {e}");
    }
    response
}

/// The advisory lock's name for `buyer` buying design `design` (`buy`).
pub fn buy_lock_key(buyer: i64, design: i64) -> String {
    format!("mf-buy-{buyer}-{design}")
}

/// `buy`, once it holds the lock for this buyer and design.
async fn buy_locked(
    state: &AppState,
    pool: &PgPool,
    stripe: &Stripe,
    user: &User,
    id: i64,
    d: &designs::DesignRow,
) -> Response {
    // an earlier checkout of theirs for it is closed first, so it's never paid twice (issue #105)
    match close_open(state, pool, id, Some(user.account_id)).await {
        Ok(()) => {}
        Err(Closing::Paying) => {
            return problem_page(
                "Buy a design",
                "You've already paid for this design and the payment is still being confirmed. It will be in your library once it is.",
            );
        }
        Err(Closing::Later) => {
            return problem_page(
                "Buy a design",
                "Stripe can't be reached just now. Please try again in a few minutes.",
            );
        }
    }
    let (Some(parts), Some(s)) = (split(d.price_cents), seller(pool, d.account_id).await) else {
        return problem_page("Buy a design", "This design can't be bought just now.");
    };
    if !s.charges_enabled || !state.publishers.allows(d.account_id) {
        return problem_page("Buy a design", "This design can't be bought just now.");
    }
    let order: Result<i64, _> = sqlx::query_scalar(
        "INSERT INTO mf_orders (buyer_account, design_id, seller_account, price_cents, fee_cents, processing_cents, seller_cents, title)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(user.account_id)
    .bind(id)
    .bind(d.account_id)
    .bind(parts.price)
    .bind(parts.fee)
    .bind(parts.processing)
    .bind(parts.seller)
    .bind(&d.title)
    .fetch_one(pool)
    .await;
    let order = match order {
        Ok(o) => o,
        Err(e) => {
            eprintln!("selling: order for {id}: {e}");
            return problem_page(
                "Buy a design",
                "Your purchase couldn't be started just now. Please try again.",
            );
        }
    };
    let name: String = d.title.chars().take(200).collect();
    let mut form: Vec<(&str, String)> = vec![
        ("mode", "payment".into()),
        // the page lasts 2 hours; the order expires a day later (`expire_orders`)
        ("expires_at", (now_secs() + CHECKOUT_SECS).to_string()),
        ("client_reference_id", order.to_string()),
        ("success_url", format!("{}/library?order={order}", stripe.public_url)),
        ("cancel_url", format!("{}/d/{id}/{}", stripe.public_url, slug(&d.title))),
        ("line_items[0][quantity]", "1".into()),
        ("line_items[0][price_data][currency]", "usd".into()),
        ("line_items[0][price_data][unit_amount]", parts.price.to_string()),
        ("line_items[0][price_data][product_data][name]", name),
        (
            "payment_intent_data[application_fee_amount]",
            parts.application_fee().to_string(),
        ),
        (
            "payment_intent_data[transfer_data][destination]",
            s.stripe_account.clone(),
        ),
        // the app's name on the buyer's card statement (issue #91)
        (
            "payment_intent_data[statement_descriptor_suffix]",
            crate::stripe::STATEMENT_SUFFIX.into(),
        ),
        ("payment_intent_data[metadata][order]", order.to_string()),
        ("payment_intent_data[metadata][app]", APP.into()),
        ("metadata[order]", order.to_string()),
        ("metadata[app]", APP.into()),
    ];
    if let Some(code) = &stripe.tax_code {
        // tax on top of the price, worked out by Stripe Tax from the buyer's address, with
        // MakerFoundry liable (https://docs.stripe.com/tax/checkout)
        form.extend([
            ("automatic_tax[enabled]", "true".to_string()),
            ("automatic_tax[liability][type]", "self".into()),
            ("billing_address_collection", "required".into()),
            ("line_items[0][price_data][tax_behavior]", "exclusive".into()),
            ("line_items[0][price_data][product_data][tax_code]", code.clone()),
        ]);
    }
    let session = stripe
        .post("/v1/checkout/sessions", &form, Some(&format!("mf-order-{order}")))
        .await;
    let (sid, url) = match &session {
        Ok(v) => (
            v.get("id").and_then(Value::as_str).unwrap_or(""),
            v.get("url").and_then(Value::as_str).unwrap_or(""),
        ),
        Err(_) => ("", ""),
    };
    if !is_stripe_id(sid, "cs_") || !url.starts_with("https://") {
        if let Err(e) = &session {
            eprintln!("selling: checkout for order {order}: {e}");
        }
        // no checkout to keep (and none can be paid: payment needs its session saved here), so
        // the order isn't left waiting, where it would stop the maker's data deletion for a day
        if let Err(e) = sqlx::query(
            "UPDATE mf_orders SET status = 'expired' WHERE id = $1 AND status = 'pending' AND stripe_session IS NULL",
        )
        .bind(order)
        .execute(pool)
        .await
        {
            eprintln!("selling: order {order}: {e}");
        }
        return problem_page(
            "Buy a design",
            "Stripe can't be reached just now. Please try again in a few minutes.",
        );
    }
    match save_session(pool, order, id, sid).await {
        Ok(true) => Redirect::to(url).into_response(),
        Ok(false) => {
            // the design was unpublished, taken down or deleted while Stripe made the checkout
            // (issue #193): the buyer never gets its address, and it's closed at Stripe too
            if let Err(e) = stripe
                .post(&format!("/v1/checkout/sessions/{sid}/expire"), &[], None)
                .await
            {
                eprintln!("selling: expiring checkout {sid} of order {order}: {e}");
            }
            problem_page("Buy a design", NOT_AVAILABLE)
        }
        Err(e) => {
            eprintln!("selling: order {order}: {e}");
            problem_page(
                "Buy a design",
                "Your purchase couldn't be started just now. Please try again.",
            )
        }
    }
}

/// Order `order`'s checkout `sid` is kept, if design `design` is still published → `true`. The
/// design's row is held (`FOR SHARE`) until it's kept, so an unpublish, takedown or deletion
/// either waits and then finds the checkout to close, or comes first and the order is expired
/// here with it (issue #193).
async fn save_session(pool: &PgPool, order: i64, design: i64, sid: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let published: Option<i64> =
        sqlx::query_scalar("SELECT id FROM mf_designs WHERE id = $1 AND status = 'published' FOR SHARE")
            .bind(design)
            .fetch_optional(&mut *tx)
            .await?;
    let status = if published.is_some() { "pending" } else { "expired" };
    sqlx::query("UPDATE mf_orders SET stripe_session = $2, status = $3 WHERE id = $1")
        .bind(order)
        .bind(sid)
        .bind(status)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(published.is_some())
}

/// A Checkout Session Stripe says is paid → order `order` paid and its sale in the ledger, once.
/// `false` (and nothing changes) unless the session is paid and is this order's, for its price
/// (plus the tax Stripe added, at most the price itself). An expired order counts too: a delayed
/// payment (a bank debit) is confirmed days after checkout, after `expire_orders` has run
/// (https://docs.stripe.com/payments/checkout/fulfill-orders).
async fn confirm_paid(conn: &mut PgConnection, order: i64, session: &Value) -> Result<bool, sqlx::Error> {
    if session.get("payment_status").and_then(Value::as_str) != Some("paid") {
        return Ok(false);
    }
    let sid = session.get("id").and_then(Value::as_str).unwrap_or("");
    let total = session.get("amount_total").and_then(Value::as_i64).unwrap_or(-1);
    let tax = session
        .pointer("/total_details/amount_tax")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    // what the price was, before the tax (a session without tax says only its total)
    let amount = session.get("amount_subtotal").and_then(Value::as_i64).unwrap_or(total);
    if !(0..=amount).contains(&tax) || amount.checked_add(tax) != Some(total) {
        eprintln!("selling: order {order}: a paid session whose amounts don't add up ({sid})");
        return Ok(false);
    }
    let currency = session.get("currency").and_then(Value::as_str).unwrap_or("");
    let intent = session.get("payment_intent").and_then(Value::as_str);
    let row = sqlx::query(
        "UPDATE mf_orders SET status = 'paid', paid_at = now(), stripe_payment_intent = $3, tax_cents = $6
         WHERE id = $1 AND stripe_session = $2 AND status IN ('pending', 'expired') AND price_cents = $4 AND currency = $5
         RETURNING seller_account, fee_cents, processing_cents, seller_cents",
    )
    .bind(order)
    .bind(sid)
    .bind(intent)
    .bind(amount)
    .bind(currency)
    .bind(tax)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM mf_orders WHERE id = $1")
            .bind(order)
            .fetch_optional(&mut *conn)
            .await?;
        if matches!(status.as_deref(), Some("pending" | "expired")) {
            eprintln!("selling: order {order}: a paid session that doesn't match it ({sid}, {amount} {currency})");
        }
        return Ok(false);
    };
    let seller: i64 = row.try_get("seller_account")?;
    for (account, kind, cents) in [
        (seller, "seller", row.try_get::<i64, _>("seller_cents")?),
        (MAKERFOUNDRY, "fee", row.try_get("fee_cents")?),
        (MAKERFOUNDRY, "processing", row.try_get("processing_cents")?),
    ] {
        ledger(conn, order, account, kind, cents, "sale").await?;
    }
    if tax > 0 {
        ledger(conn, order, MAKERFOUNDRY, "tax", tax, "sale").await?;
    }
    Ok(true)
}

/// A paid order refunded, once: the whole price taken back from the seller (Stripe reverses the
/// whole transfer; MakerFoundry still holds the application fee until `record_fee_return`).
async fn record_refund(conn: &mut PgConnection, order: i64) -> Result<bool, sqlx::Error> {
    // (less what partial refunds have taken already, issue #91)
    let before: Option<i64> =
        sqlx::query_scalar("SELECT refunded_cents FROM mf_orders WHERE id = $1 AND status = 'paid' FOR UPDATE")
            .bind(order)
            .fetch_optional(&mut *conn)
            .await?;
    let row = sqlx::query(
        "UPDATE mf_orders SET status = 'refunded', refunded_at = now(), refunded_cents = price_cents + tax_cents
         WHERE id = $1 AND status = 'paid'
         RETURNING seller_account, price_cents, tax_cents, fee_cents",
    )
    .bind(order)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(false) };
    let seller: i64 = row.try_get("seller_account")?;
    let price: i64 = row.try_get("price_cents")?;
    let tax: i64 = row.try_get("tax_cents")?;
    let fee: i64 = row.try_get("fee_cents")?;
    let (price_before, tax_before, _) = crate::disputes::parts(before.unwrap_or(0), price, tax, fee);
    ledger(conn, order, seller, "seller", -(price - price_before), "refund").await?;
    if tax > tax_before {
        // the buyer gets the tax back too
        ledger(conn, order, MAKERFOUNDRY, "tax", -(tax - tax_before), "refund").await?;
    }
    Ok(true)
}

/// A refunded order's 10% given back to its seller, once: the seller is then out only the card
/// fee, which Stripe keeps (the owner's decision, 2026-10-22; Seller Terms § 7).
async fn record_fee_return(conn: &mut PgConnection, order: i64) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        "UPDATE mf_orders SET fee_returned_at = now()
         WHERE id = $1 AND status = 'refunded' AND fee_returned_at IS NULL
         RETURNING seller_account",
    )
    .bind(order)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(false) };
    let seller: i64 = row.try_get("seller_account")?;
    let fee = fee_still_due(conn, order).await?;
    ledger(conn, order, seller, "seller", fee, "fee_return").await?;
    ledger(conn, order, MAKERFOUNDRY, "fee", -fee, "fee_return").await?;
    Ok(true)
}

/// A sale's 10% less what partial refunds have given back to the seller already (issue #91).
pub(crate) async fn fee_still_due(conn: &mut PgConnection, order: i64) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT o.fee_cents - coalesce((SELECT sum(l.cents) FROM mf_ledger l
                 WHERE l.order_id = o.id AND l.kind = 'seller' AND l.reason = 'fee_return' AND l.stripe_ref <> ''), 0)::bigint
         FROM mf_orders o WHERE o.id = $1",
    )
    .bind(order)
    .fetch_one(conn)
    .await
    .map(|n: i64| n.max(0))
}

/// The transfer that moved a sale's payment to its seller's Stripe account.
pub(crate) async fn transfer_of(stripe: &Stripe, intent: Option<&str>) -> Result<String, String> {
    let intent = intent
        .filter(|i| is_stripe_id(i, "pi_"))
        .ok_or_else(|| "the order has no Stripe payment.".to_string())?;
    let payment = stripe
        .get(&format!("/v1/payment_intents/{intent}?expand[]=latest_charge"))
        .await
        .map_err(|e| e.to_string())?;
    payment
        .pointer("/latest_charge/transfer")
        .and_then(Value::as_str)
        .filter(|t| is_stripe_id(t, "tr_"))
        .map(str::to_string)
        .ok_or_else(|| "Stripe shows no transfer to the seller for this sale.".to_string())
}

/// Whether `transfer` already has MakerFoundry's reversal for `order` and `reason`: a reversal
/// isn't made twice, even when recording the first one failed.
pub(crate) async fn reversed(stripe: &Stripe, transfer: &str, order: i64, reason: &str) -> Result<bool, String> {
    let t = stripe
        .get(&format!("/v1/transfers/{transfer}"))
        .await
        .map_err(|e| e.to_string())?;
    let order = order.to_string();
    Ok(t.pointer("/reversals/data")
        .and_then(Value::as_array)
        .is_some_and(|rs| {
            rs.iter().any(|r| {
                r.pointer("/metadata/order").and_then(Value::as_str) == Some(order.as_str())
                    && r.pointer("/metadata/reason").and_then(Value::as_str) == Some(reason)
            })
        }))
}

/// Takes `cents` back from the seller's share of `order`'s payment, once for `reason`.
pub(crate) async fn reverse(
    stripe: &Stripe,
    intent: Option<&str>,
    order: i64,
    cents: i64,
    reason: &str,
) -> Result<(), String> {
    let transfer = transfer_of(stripe, intent).await?;
    if reversed(stripe, &transfer, order, reason).await? {
        return Ok(());
    }
    stripe
        .post(
            &format!("/v1/transfers/{transfer}/reversals"),
            &[
                ("amount", cents.to_string()),
                ("metadata[order]", order.to_string()),
                ("metadata[reason]", reason.to_string()),
            ],
            Some(&format!("mf-reverse-{reason}-{order}")),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// A paid (or disputed, issue #90), taxed sale's tax taken back from the seller's Stripe account to
/// MakerFoundry's, once
/// (https://docs.stripe.com/tax/tax-for-marketplaces#withhold-collected-tax-amount): after the
/// payment's confirmed, and again from the sweep until it's done.
pub async fn withhold_tax(stripe: &Stripe, pool: &PgPool, order: i64) -> Result<(), String> {
    let row = sqlx::query(
        "SELECT stripe_payment_intent, tax_cents FROM mf_orders
         WHERE id = $1 AND status IN ('paid', 'disputed', 'chargeback') AND tax_cents > 0 AND tax_withheld_at IS NULL",
    )
    .bind(order)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some(row) = row else { return Ok(()) };
    let intent: Option<String> = row.try_get("stripe_payment_intent").unwrap_or(None);
    let tax: i64 = row.try_get("tax_cents").unwrap_or(0);
    reverse(stripe, intent.as_deref(), order, tax, "sales_tax").await?;
    sqlx::query("UPDATE mf_orders SET tax_withheld_at = now() WHERE id = $1 AND tax_withheld_at IS NULL")
        .bind(order)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The sweep: taxed sales whose tax is still with the seller (Stripe couldn't be reached when they
/// were paid), up to 50 at a time.
pub async fn withhold_taxes(stripe: &Stripe, pool: &PgPool) -> Result<(), sqlx::Error> {
    let orders: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM mf_orders WHERE status IN ('paid', 'disputed', 'chargeback') AND tax_cents > 0 AND tax_withheld_at IS NULL
         ORDER BY id LIMIT 50",
    )
    .fetch_all(pool)
    .await?;
    for order in orders {
        if let Err(e) = withhold_tax(stripe, pool, order).await {
            eprintln!("selling: tax of order {order}: {e}");
        }
    }
    Ok(())
}

pub(crate) async fn ledger(
    conn: &mut PgConnection,
    order: i64,
    account: i64,
    kind: &str,
    cents: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    ledger_ref(conn, order, account, kind, cents, reason, "").await
}

/// A ledger row, once for its order, kind, reason and `stripe_ref` (a refund's id, or the total
/// refunded so far: one order may have several partial refunds, issue #91).
pub(crate) async fn ledger_ref(
    conn: &mut PgConnection,
    order: i64,
    account: i64,
    kind: &str,
    cents: i64,
    reason: &str,
    stripe_ref: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mf_ledger (order_id, account_id, kind, cents, reason, stripe_ref) VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (order_id, kind, reason, stripe_ref) DO NOTHING",
    )
    .bind(order)
    .bind(account)
    .bind(kind)
    .bind(cents)
    .bind(reason)
    .bind(stripe_ref)
    .execute(conn)
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------- Stripe's webhook

/// Stripe's events: believed only with a good signature, each handled once (`mf_stripe_events`),
/// and only acknowledged once handled, so Stripe sends it again after a failure.
pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(stripe) = state.stripe.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let signature = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !stripe.verify(signature, &body, now_secs()) {
        return (StatusCode::BAD_REQUEST, "bad signature").into_response();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "bad event").into_response();
    };
    let Some(pool) = state.db.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match handle_event(pool, &event).await {
        Ok(new) => {
            // a chargeback (issue #90): the seller's share taken back, or given back, once
            if let Some(intent) = crate::disputes::disputed_intent(&event) {
                crate::disputes::after_event(&state, pool, &intent, new).await;
            }
            // a refund made outside the admin (issue #91): the seller's transfer reversed if Stripe didn't
            if event.get("type").and_then(Value::as_str) == Some("charge.refunded")
                && let Some(intent) = event.pointer("/data/object/payment_intent").and_then(Value::as_str)
            {
                crate::refunds::after_event(&state, pool, intent).await;
                if new && let Some(charge) = event.pointer("/data/object") {
                    crate::shop_orders::after::partly_refunded(&state, pool, charge).await;
                }
            }
            if let Some(order) = paid_order(&event)
                && let Err(e) = withhold_tax(stripe, pool, order).await
            {
                // (the sweep tries again)
                eprintln!("selling: tax of order {order}: {e}");
            }
            (StatusCode::OK, "ok").into_response()
        }
        Err(e) => {
            eprintln!(
                "selling: event {}: {e}",
                event.get("id").and_then(Value::as_str).unwrap_or("?")
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The order of a MakerFoundry checkout that an event says is paid.
fn paid_order(event: &Value) -> Option<i64> {
    let kind = event.get("type").and_then(Value::as_str)?;
    if kind != "checkout.session.completed" && kind != "checkout.session.async_payment_succeeded" {
        return None;
    }
    let object = event.pointer("/data/object")?;
    if object.pointer("/metadata/app").and_then(Value::as_str) != Some(APP) {
        return None;
    }
    object.pointer("/metadata/order")?.as_str()?.parse().ok()
}

/// → whether the event was new (not handled before).
async fn handle_event(pool: &PgPool, event: &Value) -> Result<bool, sqlx::Error> {
    let id = event.get("id").and_then(Value::as_str).unwrap_or("");
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let object = event.pointer("/data/object").unwrap_or(&Value::Null);
    if id.is_empty() || id.len() > 255 {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let new = sqlx::query("INSERT INTO mf_stripe_events (id, kind) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
        .bind(id)
        .bind(kind.chars().take(100).collect::<String>())
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if new == 0 {
        // handled before
        return tx.commit().await.map(|()| false);
    }
    match kind {
        // (the Stripe account may be shared with StitchFoundry's credit packs: only checkouts
        // labelled as MakerFoundry's are MakerFoundry's)
        "checkout.session.completed" | "checkout.session.async_payment_succeeded"
            if object.pointer("/metadata/app").and_then(Value::as_str) == Some(APP) =>
        {
            let order = object
                .pointer("/metadata/order")
                .and_then(Value::as_str)
                .and_then(|o| o.parse::<i64>().ok());
            if let Some(order) = order {
                confirm_paid(&mut tx, order, object).await?;
            }
            // an order from a shop (MF-83)
            if let Some(reference) = object.pointer("/metadata/shop_order").and_then(Value::as_str) {
                crate::shop_orders::orders::confirm_paid(&mut tx, reference, object)
                    .await
                    .map_err(sqlx::Error::Protocol)?;
            }
            if let Some(intent) = object.get("payment_intent").and_then(Value::as_str) {
                apply_held(&mut tx, intent).await?;
            }
        }
        // (a refund or dispute heard before its payment's confirmation is held until then: #226)
        "charge.refunded" | "charge.dispute.created" | "charge.dispute.closed" => {
            let intent = object.get("payment_intent").and_then(Value::as_str).unwrap_or("");
            if is_stripe_id(intent, "pi_") && !intent_known(&mut tx, intent).await? {
                hold(&mut tx, id, kind, intent, object).await?;
            } else {
                charge_event(&mut tx, kind, object).await?;
            }
        }
        "account.updated" => {
            let at = event.get("created").and_then(Value::as_i64).unwrap_or_else(now_secs);
            save_status(&mut tx, object, at).await?;
        }
        "checkout.session.expired" => {
            sqlx::query("UPDATE mf_orders SET status = 'expired' WHERE stripe_session = $1 AND status = 'pending'")
                .bind(object.get("id").and_then(Value::as_str).unwrap_or(""))
                .execute(&mut *tx)
                .await?;
        }
        _ => {}
    }
    tx.commit().await.map(|()| true)
}

/// A refund or dispute event for a payment, applied in the webhook's transaction.
async fn charge_event(conn: &mut PgConnection, kind: &str, object: &Value) -> Result<(), sqlx::Error> {
    match kind {
        // chargebacks (issue #90): the order blocked, or unblocked; the money moves after
        "charge.dispute.created" => crate::disputes::record_created(conn, object).await,
        "charge.dispute.closed" => crate::disputes::record_closed(conn, object).await,
        "charge.refunded" => {
            // a full refund ends the sale; a partial one (made in the Stripe Dashboard, issue #91)
            // is recorded and the sale goes on
            let full = object.get("refunded").and_then(Value::as_bool) == Some(true);
            let so_far = object.get("amount_refunded").and_then(Value::as_i64).unwrap_or(0);
            if let Some(intent) = object.get("payment_intent").and_then(Value::as_str) {
                let order: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM mf_orders WHERE stripe_payment_intent = $1")
                        .bind(intent)
                        .fetch_optional(&mut *conn)
                        .await?;
                if let Some(order) = order {
                    if full {
                        record_refund(&mut *conn, order).await?;
                    } else if so_far > 0 {
                        crate::refunds::record_partial(&mut *conn, order, so_far).await?;
                    }
                    // whether Stripe reversed the seller's transfer is checked after (`refunds::check`)
                    sqlx::query("UPDATE mf_orders SET refund_check_due = true WHERE id = $1")
                        .bind(order)
                        .execute(&mut *conn)
                        .await?;
                }
                // an order from a shop (MF-84)
                if full {
                    crate::shop_orders::after::refunded_by_stripe(&mut *conn, intent).await?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// What a held event keeps of its object: ids, amounts and status (never a name, an address or
/// card details).
const HELD_KEYS: [&str; 7] = [
    "id",
    "object",
    "payment_intent",
    "refunded",
    "amount_refunded",
    "amount",
    "status",
];

/// Whether a design order or a shop order has been paid with `intent`.
async fn intent_known(conn: &mut PgConnection, intent: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mf_orders WHERE stripe_payment_intent = $1)
             OR EXISTS (SELECT 1 FROM mf_shop_orders WHERE stripe_payment_intent = $1)",
    )
    .bind(intent)
    .fetch_one(&mut *conn)
    .await
}

/// A refund or dispute for a payment no order has yet (Stripe sends events in any order,
/// https://docs.stripe.com/webhooks#event-ordering): kept until the payment is confirmed (#226).
async fn hold(
    conn: &mut PgConnection,
    event: &str,
    kind: &str,
    intent: &str,
    object: &Value,
) -> Result<(), sqlx::Error> {
    let kept: serde_json::Map<String, Value> = HELD_KEYS
        .iter()
        .filter_map(|k| object.get(*k).map(|v| ((*k).to_string(), v.clone())))
        .collect();
    sqlx::query(
        "INSERT INTO mf_stripe_held (event_id, kind, intent, object) VALUES ($1, $2, $3, $4)
         ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event)
    .bind(kind)
    .bind(intent)
    .bind(Value::Object(kept))
    .execute(&mut *conn)
    .await
    .map(|_| ())
}

/// Once an order has been paid with `intent`: the refunds and disputes held for it applied, in the
/// order they came, and forgotten. (The money steps follow from the refund and dispute sweeps.)
async fn apply_held(conn: &mut PgConnection, intent: &str) -> Result<(), sqlx::Error> {
    if !intent_known(conn, intent).await? {
        return Ok(());
    }
    let held: Vec<(String, Value)> = sqlx::query_as(
        "WITH gone AS (DELETE FROM mf_stripe_held WHERE intent = $1 RETURNING id, kind, object)
         SELECT kind, object FROM gone ORDER BY id",
    )
    .bind(intent)
    .fetch_all(&mut *conn)
    .await?;
    for (kind, object) in &held {
        charge_event(conn, kind, object).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- the buyer's library

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct LibraryQuery {
    order: Option<i64>,
}

/// A buyer's purchases. Coming back from Stripe (`?order=`), the order is checked with Stripe
/// straight away, so the download is there without waiting for the webhook.
pub async fn library(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<LibraryQuery>) -> Response {
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    if let (Some(order), Some(stripe)) = (q.order, state.stripe.as_ref()) {
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT stripe_session FROM mf_orders WHERE id = $1 AND buyer_account = $2 AND status = 'pending'",
        )
        .bind(order)
        .bind(user.account_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if let Some(sid) = pending.filter(|s| is_stripe_id(s, "cs_")) {
            match stripe.get(&format!("/v1/checkout/sessions/{sid}")).await {
                Ok(session) => {
                    let done = async {
                        let mut tx = pool.begin().await?;
                        if confirm_paid(&mut tx, order, &session).await?
                            && let Some(intent) = session.get("payment_intent").and_then(Value::as_str)
                        {
                            apply_held(&mut tx, intent).await?;
                        }
                        tx.commit().await
                    };
                    if let Err(e) = done.await {
                        eprintln!("selling: order {order}: {e}");
                    } else if let Err(e) = withhold_tax(stripe, pool, order).await {
                        eprintln!("selling: tax of order {order}: {e}");
                    }
                }
                Err(e) => eprintln!("selling: order {order}: {e}"),
            }
        }
    }
    let rows = sqlx::query(
        "SELECT o.id, o.design_id, o.title, o.price_cents, o.tax_cents, o.status, to_char(o.created_at, 'YYYY-MM-DD') AS at
         FROM mf_orders o WHERE o.buyer_account = $1 AND (o.status IN ('paid', 'refunded', 'disputed', 'chargeback') OR o.id = $2)
         ORDER BY o.created_at DESC LIMIT 500",
    )
    .bind(user.account_id)
    .bind(q.order.unwrap_or(0))
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let items: String = rows
        .iter()
        .map(|r| {
            let design: Option<i64> = r.try_get("design_id").ok().flatten();
            let title: String = r.try_get("title").unwrap_or_default();
            let status: String = r.try_get("status").unwrap_or_default();
            let at: String = r.try_get("at").unwrap_or_default();
            let price: i64 = r.try_get("price_cents").unwrap_or(0);
            let tax: i64 = r.try_get("tax_cents").unwrap_or(0);
            let price = if tax > 0 {
                format!("{} + {} tax", dollars(price), dollars(tax))
            } else {
                dollars(price)
            };
            let name = match design {
                Some(d) => format!(r#"<a href="/d/{d}/{}">{}</a>"#, slug(&title), escape(&title)),
                None => escape(&title),
            };
            let action = match (status.as_str(), design) {
                ("paid", Some(d)) => format!(r#"<a class="button" href="/d/{d}/download">Download</a>"#),
                ("paid", None) => r#"<span class="muted">The design has been deleted.</span>"#.into(),
                ("refunded", _) => r#"<span class="muted">Refunded</span>"#.into(),
                ("disputed", _) => r#"<span class="muted">This payment is disputed with your bank: the download is paused until the dispute is closed.</span>"#.into(),
                ("chargeback", _) => r#"<span class="muted">Charged back: your bank returned the payment.</span>"#.into(),
                ("expired", _) => r#"<span class="muted">Not paid for: the purchase wasn't finished.</span>"#.into(),
                _ => r#"<span class="muted">Waiting for the payment to be confirmed. This page shows the download once it is: reload it in a minute.</span>"#.into(),
            };
            format!(
                r#"<li class="report"><p><strong>{name}</strong> <span class="muted">· {price} · {at}</span></p><div class="actions">{action}</div></li>"#,
                at = escape(&at),
            )
        })
        .collect();
    let body = if rows.is_empty() {
        r#"<p class="lead">You haven't bought a design yet. <a href="/browse">Browse designs</a></p>"#.to_string()
    } else {
        format!(r#"<ul class="reports">{items}</ul>"#)
    };
    private(
        "Your library · MakerFoundry",
        &format!(
            r#"<section class="design"><h1>Your library</h1><p class="muted">The designs you've bought, to download whenever you need them.</p>{body}</section>"#
        ),
        true,
    )
}

// ---------------------------------------------------------------- when a sale is paid out

/// Days since 1970-01-01 for a proportional Gregorian date (Hinnant's public-domain algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of `days_from_civil`: (year, month, day).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// `(available_on, paid_on)` for a sale paid on `paid` (`(year, month, day)`, UTC): the money is
/// available `delay_days` later and Stripe pays it on the next 1st of a month (monthly schedule,
/// anchor day 1). A sale that becomes available on a 1st is shown as paid on the *next* 1st
/// ("strictly after"), so the page never promises an earlier date than Stripe keeps; Stripe's
/// docs (https://docs.stripe.com/connect/manage-payout-schedule) don't spell out that edge.
pub(crate) fn payout_dates(paid: (i64, i64, i64), delay_days: u32) -> ((i64, i64, i64), (i64, i64, i64)) {
    let day = days_from_civil(paid.0, paid.1, paid.2) + i64::from(delay_days);
    let available = civil_from_days(day);
    let (y, m) = if available.1 >= 12 {
        (available.0 + 1, 1)
    } else {
        (available.0, available.1 + 1)
    };
    (available, (y, m, 1))
}

fn parse_ymd(s: &str) -> Option<(i64, i64, i64)> {
    let mut parts = s.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn ymd_text((y, m, d): (i64, i64, i64)) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------- the seller's sales

pub async fn sales(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (Some(user), Some(pool)) = (current_user(&state, &headers).await, state.db.as_ref()) else {
        return Redirect::to("/signin").into_response();
    };
    let rows = sqlx::query(
        "SELECT o.title, o.design_id, o.price_cents, o.fee_cents, o.processing_cents, o.seller_cents, o.status,
                to_char(o.paid_at, 'YYYY-MM-DD') AS at
         FROM mf_orders o WHERE o.seller_account = $1 AND o.status IN ('paid', 'refunded', 'disputed', 'chargeback')
         ORDER BY o.paid_at DESC LIMIT 500",
    )
    .bind(user.account_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    // the days this seller's money is held (their Stripe account's setting, else the site's)
    let delay: u32 =
        sqlx::query_scalar::<_, Option<i32>>("SELECT payout_delay_days FROM mf_sellers WHERE account_id = $1")
            .bind(user.account_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten()
            .and_then(|d| u32::try_from(d).ok())
            .or_else(|| state.stripe.as_ref().map(|s| s.payout_delay_days))
            .unwrap_or(crate::stripe::DEFAULT_PAYOUT_DELAY_DAYS);
    // the totals come from the ledger, which refunds have already reversed
    let earned: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(cents), 0)::bigint FROM mf_ledger WHERE account_id = $1 AND kind = 'seller'",
    )
    .bind(user.account_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let lines: String = rows
        .iter()
        .map(|r| {
            let cents = |c: &str| dollars(r.try_get::<i64, _>(c).unwrap_or(0));
            let title: String = r.try_get("title").unwrap_or_default();
            let status: String = r.try_get("status").unwrap_or_default();
            let at = r.try_get::<Option<String>, _>("at").ok().flatten().unwrap_or_default();
            let dates = match (status.as_str(), parse_ymd(&at)) {
                ("paid", Some(paid)) => {
                    let (available, payout) = payout_dates(paid, delay);
                    format!(
                        r#"<p class="muted">Available on {} · Paid on (expected) {}</p>"#,
                        ymd_text(available),
                        ymd_text(payout)
                    )
                }
                _ => String::new(),
            };
            format!(
                r#"<li class="report"><p><strong>{title}</strong> <span class="muted">· {at}{refunded}</span></p><p>{price} − fee {fee} − card fee {card} = <strong>{you}</strong></p>{dates}</li>"#,
                title = escape(&title),
                at = escape(&at),
                refunded = match status.as_str() {
                    "refunded" => " · refunded: the card fee stays with Stripe",
                    "disputed" => " · disputed by the buyer: the price is taken back until the dispute closes",
                    "chargeback" => " · charged back: the buyer's bank returned the payment",
                    _ => "",
                },
                price = cents("price_cents"),
                fee = cents("fee_cents"),
                card = cents("processing_cents"),
                you = cents("seller_cents"),
            )
        })
        .collect();
    let body = if rows.is_empty() {
        r#"<p class="lead">No sales yet.</p>"#.to_string()
    } else {
        format!(
            r#"<dl class="facts"><div><dt>Sales</dt><dd>{n}</dd></div><div><dt>Your earnings</dt><dd>{earned}</dd></div></dl><ul class="reports">{lines}</ul><p class="muted">Payouts are made through Stripe once a month, generally on the 1st, for sales at least {delay} days old (Seller Terms § 6). Bank and Stripe timing can vary.</p>"#,
            n = rows.len(),
            earned = dollars(earned),
        )
    };
    let banner = terms_banner(&state, pool, user.account_id, "sales").await;
    private(
        "Your sales · MakerFoundry",
        &format!(
            r#"{banner}<section class="design"><h1>Your sales</h1><p class="muted">Stripe pays your earnings into your bank once a month. <a href="/account/selling">Selling</a></p>{body}</section>"#
        ),
        true,
    )
}

// ---------------------------------------------------------------- refunds (admins)

pub async fn orders(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, pool) = match crate::moderation::admin(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    order_list(&pool, "").await
}

pub(crate) async fn order_list(pool: &PgPool, note: &str) -> Response {
    let rows = sqlx::query(
        "SELECT id, title, price_cents, status, fee_returned_at IS NULL AS fee_waiting, buyer_account, seller_account,
                to_char(created_at, 'YYYY-MM-DD HH24:MI') AS at,
                dispute_id IS NOT NULL AS disputed, dispute_outcome,
                (status IN ('disputed', 'chargeback') AND (dispute_reversed_at IS NULL OR dispute_fee_returned_at IS NULL))
                  OR (status = 'paid' AND dispute_id IS NOT NULL AND dispute_restored_at IS NULL) AS dispute_waiting
         FROM mf_orders WHERE status IN ('paid', 'refunded', 'disputed', 'chargeback') ORDER BY created_at DESC LIMIT 200",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let items: String = rows
        .iter()
        .map(|r| {
            let id: i64 = r.try_get("id").unwrap_or(0);
            let status: String = r.try_get("status").unwrap_or_default();
            let dispute = if r.try_get("dispute_waiting").unwrap_or(false) {
                r#" · <strong>dispute: Stripe's steps aren't all done yet (tried again every 10 minutes)</strong>"#.to_string()
            } else if r.try_get("disputed").unwrap_or(false) {
                let outcome: String = r.try_get("dispute_outcome").unwrap_or_default();
                if outcome.is_empty() {
                    " · disputed".to_string()
                } else {
                    format!(" · dispute closed: {}", escape(&outcome))
                }
            } else {
                String::new()
            };
            let refund = if status == "paid" {
                format!(r#"<form method="post" action="/admin/orders/{id}/refund"><button type="submit" class="secondary">Refund in full</button></form>"#)
            } else if r.try_get("fee_waiting").unwrap_or(false) {
                format!(r#"<form method="post" action="/admin/orders/{id}/fee-back"><button type="submit" class="secondary">Give the fee back</button></form>"#)
            } else {
                String::new()
            };
            format!(
                r#"<li class="report"><p><strong>{title}</strong> <span class="muted">· order {id} · {at}</span></p><p>{price} · {status}{dispute} · buyer {b}, seller {s}</p><div class="actions">{refund}</div></li>"#,
                title = escape(&r.try_get::<String, _>("title").unwrap_or_default()),
                at = escape(&r.try_get::<String, _>("at").unwrap_or_default()),
                price = dollars(r.try_get("price_cents").unwrap_or(0)),
                status = escape(&status),
                b = r.try_get::<i64, _>("buyer_account").unwrap_or(0),
                s = r.try_get::<i64, _>("seller_account").unwrap_or(0),
            )
        })
        .collect();
    let note = if note.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="problem" role="alert">{}</p>"#, escape(note))
    };
    // sellers Stripe has paused, and why (issue #91)
    let paused: Vec<(i64, String)> = sqlx::query_as(
        "SELECT account_id, disabled_reason FROM mf_sellers WHERE disabled_reason <> '' ORDER BY account_id LIMIT 200",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let paused = if paused.is_empty() {
        String::new()
    } else {
        let items: String = paused
            .iter()
            .map(|(a, r)| {
                format!(
                    "<li>seller {a}: {} <span class=\"muted\">({})</span></li>",
                    disabled_words(r),
                    escape(r)
                )
            })
            .collect();
        format!(r#"<h2>Sellers Stripe has paused</h2><ul>{items}</ul>"#)
    };
    let delay = r#"<form method="post" action="/admin/sellers/payout-delay"><button type="submit" class="secondary">Set the payout delay on every seller's Stripe account</button></form>"#;
    private(
        "Orders · MakerFoundry",
        &format!(
            r#"<section class="design"><h1>Orders</h1>{note}{paused}{delay}<p class="muted">A refund gives the buyer back the whole price, taken back from the seller, and then MakerFoundry's 10% goes back to the seller: the seller bears the card fee Stripe keeps (Seller Terms § 7). <a href="/admin">Reports</a></p><ul class="reports">{items}</ul></section>"#
        ),
        true,
    )
}

/// An admin's full refund of a paid order (Seller Terms § 7): the buyer gets the whole price back
/// and the seller's transfer is reversed (https://docs.stripe.com/connect/destination-charges,
/// "Issue refunds"); MakerFoundry keeps the application fee at first, then gives its 10% back to
/// the seller (`return_fee`), so the seller bears only the card fee Stripe keeps.
pub async fn refund(State(state): State<AppState>, headers: HeaderMap, Path(order): Path<i64>) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (admin, pool) = match crate::moderation::admin(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Some(stripe) = state.stripe.as_ref() else {
        return order_list(&pool, "Selling isn't switched on.").await;
    };
    let row = sqlx::query(
        "SELECT stripe_payment_intent, price_cents - (price_cents * refunded_cents / greatest(price_cents + tax_cents, 1)) AS price_cents, tax_cents
         FROM mf_orders WHERE id = $1 AND status = 'paid'",
    )
    .bind(order)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let paid = row.as_ref().and_then(|r| {
        let intent: Option<String> = r.try_get("stripe_payment_intent").ok().flatten();
        Some((
            intent?,
            r.try_get::<i64, _>("price_cents").ok()?,
            r.try_get::<i64, _>("tax_cents").ok()?,
        ))
    });
    let Some((intent, price, tax)) = paid else {
        return order_list(&pool, &format!("Order {order} isn't a paid order.")).await;
    };
    // a taxed sale: the tax first (if it's still with the seller), then the price, taken back from
    // the seller by MakerFoundry itself, since Stripe's reverse_transfer would reverse the whole
    // payment, tax included, from what's left of the transfer
    if tax > 0 {
        let back = async {
            withhold_tax(stripe, &pool, order).await?;
            reverse(stripe, Some(&intent), order, price, "refund").await
        };
        if let Err(e) = back.await {
            eprintln!("selling: refund {order}: {e}");
            return order_list(
                &pool,
                &format!("Order {order} couldn't be refunded: the price couldn't be taken back from the seller ({e}). Nothing was refunded; try again."),
            )
            .await;
        }
        let _ =
            sqlx::query("UPDATE mf_orders SET refund_reversed_at = now() WHERE id = $1 AND refund_reversed_at IS NULL")
                .bind(order)
                .execute(&pool)
                .await
                // (only a record: `reverse` checks Stripe itself before reversing again)
                .map_err(|e| eprintln!("selling: refund {order}: {e}"));
    }
    let refunded = stripe
        .post(
            "/v1/refunds",
            &[
                ("payment_intent", intent),
                ("reverse_transfer", (tax == 0).to_string()),
                // the 10% goes back separately, without the card fee (`return_fee`)
                ("refund_application_fee", "false".into()),
                ("metadata[order]", order.to_string()),
                ("metadata[admin]", admin.account_id.to_string()),
            ],
            Some(&format!("mf-refund-{order}")),
        )
        .await;
    match refunded {
        Ok(v) if v.get("status").and_then(Value::as_str) != Some("failed") => {
            let done = async {
                let mut tx = pool.begin().await?;
                record_refund(&mut tx, order).await?;
                tx.commit().await
            };
            if let Err(e) = done.await {
                // (Stripe's charge.refunded event records it when it comes)
                eprintln!("selling: refund {order}: {e}");
            }
            let note = match return_fee(stripe, &pool, order).await {
                Ok(()) => format!("Order {order} refunded, and MakerFoundry's fee given back to the seller."),
                Err(why) => format!("Order {order} refunded, but {why}"),
            };
            order_list(&pool, &note).await
        }
        Ok(_) => order_list(&pool, &format!("Stripe couldn't refund order {order}.")).await,
        Err(e) => {
            eprintln!("selling: refund {order}: {e}");
            order_list(&pool, &format!("Order {order} couldn't be refunded: {e}")).await
        }
    }
}

/// Trying again to give a refunded order's 10% back to its seller (after Stripe couldn't the
/// first time).
pub async fn fee_back(State(state): State<AppState>, headers: HeaderMap, Path(order): Path<i64>) -> Response {
    if !same_origin(&headers) {
        return forbidden();
    }
    let (_, pool) = match crate::moderation::admin(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Some(stripe) = state.stripe.as_ref() else {
        return order_list(&pool, "Selling isn't switched on.").await;
    };
    let note = match return_fee(stripe, &pool, order).await {
        Ok(()) => format!("MakerFoundry's fee for order {order} given back to the seller."),
        Err(why) => format!("Order {order}: {why}"),
    };
    order_list(&pool, &note).await
}

/// A refunded order's 10% back to its seller, as a partial refund of the sale's application fee
/// (https://docs.stripe.com/api/fee_refunds/create), once; `Err` says why not, for the admin.
pub(crate) async fn return_fee(stripe: &Stripe, pool: &PgPool, order: i64) -> Result<(), String> {
    let row = sqlx::query(
        "SELECT stripe_payment_intent, fee_cents FROM mf_orders
         WHERE id = $1 AND status = 'refunded' AND fee_returned_at IS NULL",
    )
    .bind(order)
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        eprintln!("selling: fee back {order}: {e}");
        "the fee couldn't be given back just now.".to_string()
    })?
    .ok_or_else(|| "there's no fee waiting to go back to the seller.".to_string())?;
    let intent: Option<String> = row.try_get("stripe_payment_intent").unwrap_or(None);
    let fee: i64 = match pool.acquire().await {
        Ok(mut conn) => fee_still_due(&mut conn, order)
            .await
            .unwrap_or_else(|_| row.try_get("fee_cents").unwrap_or(0)),
        Err(_) => row.try_get("fee_cents").unwrap_or(0),
    };
    let not_now =
        "Stripe couldn't give MakerFoundry's fee back to the seller just now: try again with Give the fee back.";
    if fee > 0 {
        let intent = intent
            .filter(|i| is_stripe_id(i, "pi_"))
            .ok_or_else(|| "the order has no Stripe payment.".to_string())?;
        let payment = stripe
            .get(&format!("/v1/payment_intents/{intent}?expand[]=latest_charge"))
            .await
            .map_err(|e| {
                eprintln!("selling: fee back {order}: {e}");
                not_now.to_string()
            })?;
        let application_fee = payment
            .pointer("/latest_charge/application_fee")
            .and_then(Value::as_str)
            .filter(|f| is_stripe_id(f, "fee_"))
            .ok_or_else(|| "Stripe shows no application fee for this sale.".to_string())?;
        stripe
            .post(
                &format!("/v1/application_fees/{application_fee}/refunds"),
                &[("amount", fee.to_string()), ("metadata[order]", order.to_string())],
                Some(&format!("mf-fee-back-{order}")),
            )
            .await
            .map_err(|e| {
                eprintln!("selling: fee back {order}: {e}");
                not_now.to_string()
            })?;
    }
    let done = async {
        let mut tx = pool.begin().await?;
        record_fee_return(&mut tx, order).await?;
        tx.commit().await
    };
    done.await.map_err(|e| {
        eprintln!("selling: fee back {order}: {e}");
        "Stripe gave the fee back, but it couldn't be recorded: try again with Give the fee back.".to_string()
    })
}

/// The price part of a design's public page: the button to download or to buy.
pub async fn buy_html(
    state: &AppState,
    pool: &PgPool,
    viewer: Option<&User>,
    id: i64,
    price: i64,
    licence: &str,
) -> String {
    let licence = format!(r#" <span class="muted">{licence}</span>"#);
    if price == 0 {
        return format!(
            r#"<p class="actions"><a class="button" href="/d/{id}/download">Download free</a>{licence}</p>"#
        );
    }
    let price_text = dollars(price);
    let Some(user) = viewer else {
        return format!(
            r#"<p class="actions"><a class="button" href="/signin">Sign in to buy · {price_text}</a>{licence}</p>"#
        );
    };
    let staff = state.admins.contains(&user.account_id);
    let owner = sqlx::query_scalar::<_, i64>("SELECT account_id FROM mf_designs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .is_ok_and(|a| a == user.account_id);
    if owner || staff {
        format!(
            r#"<p class="actions"><a class="button" href="/d/{id}/download">Download</a> <span class="muted">{price_text}{note}</span>{licence}</p>"#,
            note = if owner { " · your design" } else { "" }
        )
    } else if bought(pool, user.account_id, id).await {
        format!(
            r#"<p class="actions"><a class="button" href="/d/{id}/download">Download</a> <span class="muted">You bought this</span>{licence}</p>"#
        )
    } else if !seller_accepted_for(state, pool, id).await {
        format!(r#"<p class="actions"><span class="muted">{NOT_AVAILABLE}</span>{licence}</p>"#)
    } else {
        format!(
            r#"<form method="post" action="/d/{id}/buy" class="actions"><button type="submit">Buy · {price_text}</button>{licence}</form>"#
        )
    }
}

/// `seller_accepted` for design `id`'s seller; no seller found counts as not accepted.
async fn seller_accepted_for(state: &AppState, pool: &PgPool, id: i64) -> bool {
    match sqlx::query_scalar::<_, i64>("SELECT account_id FROM mf_designs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
    {
        Ok(a) => seller_accepted(state, pool, a).await,
        Err(_) => false,
    }
}

/// Prices as typed in a design's details → cents, or why not.
pub fn check_price(text: &str) -> Result<i64, String> {
    let range = format!(
        "Give a price from {} to {}, or 0 to share the design free.",
        dollars(money::MIN_PRICE),
        dollars(money::MAX_PRICE)
    );
    match money::parse_dollars(text) {
        Some(0) => Ok(0),
        Some(c) if (money::MIN_PRICE..=money::MAX_PRICE).contains(&c) => Ok(c),
        _ => Err(range),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_are_checked() {
        assert_eq!(check_price(""), Ok(0));
        assert_eq!(check_price("4.50"), Ok(450));
        assert_eq!(check_price("$200"), Ok(20_000));
        assert!(check_price("0.50").is_err());
        assert!(check_price("201").is_err());
        assert!(check_price("abc").is_err());
    }

    #[test]
    fn payouts_are_on_the_next_first_after_the_hold() {
        let d = |y, m, d| (y, m, d);
        assert_eq!(payout_dates(d(2026, 10, 1), 14), (d(2026, 10, 15), d(2026, 11, 1)));
        assert_eq!(payout_dates(d(2026, 10, 10), 14), (d(2026, 10, 24), d(2026, 11, 1)));
        assert_eq!(payout_dates(d(2026, 10, 20), 14), (d(2026, 11, 3), d(2026, 12, 1)));
        assert_eq!(payout_dates(d(2026, 10, 31), 14), (d(2026, 11, 14), d(2026, 12, 1)));
        // the year rolls over
        assert_eq!(payout_dates(d(2026, 12, 20), 14), (d(2027, 1, 3), d(2027, 2, 1)));
        assert_eq!(payout_dates(d(2026, 12, 1), 14), (d(2026, 12, 15), d(2027, 1, 1)));
        // no hold; and a leap day
        assert_eq!(payout_dates(d(2026, 10, 5), 0), (d(2026, 10, 5), d(2026, 11, 1)));
        assert_eq!(payout_dates(d(2028, 2, 20), 10), (d(2028, 3, 1), d(2028, 4, 1)));
    }

    #[test]
    fn dates_are_read_and_written_as_yyyy_mm_dd() {
        assert_eq!(parse_ymd("2026-11-09"), Some((2026, 11, 9)));
        for bad in ["", "2026-13-01", "2026-11", "2026-11-09-1", "x-y-z", "2026-00-10"] {
            assert_eq!(parse_ymd(bad), None, "{bad}");
        }
        assert_eq!(ymd_text((2027, 2, 1)), "2027-02-01");
    }

    #[test]
    fn stripe_ids_are_checked_before_going_in_a_path() {
        assert!(is_stripe_id("acct_1AbC", "acct_"));
        assert!(is_stripe_id("cs_test_a1B2", "cs_"));
        for bad in ["acct_", "acct_../x", "cs_1", "acct_a/b", "acct_a?b"] {
            assert!(!is_stripe_id(bad, "acct_"), "{bad}");
        }
    }

    #[test]
    fn only_our_paid_checkouts_give_an_order() {
        let ev = |kind: &str, app: &str, order: &str| serde_json::json!({"type": kind, "data": {"object": {"metadata": {"app": app, "order": order}}}});
        for kind in ["checkout.session.completed", "checkout.session.async_payment_succeeded"] {
            assert_eq!(paid_order(&ev(kind, APP, "42")), Some(42), "{kind}");
        }
        // other events, other apps sharing the Stripe account, and bad order ids give nothing
        assert_eq!(
            paid_order(&ev("checkout.session.async_payment_failed", APP, "42")),
            None
        );
        assert_eq!(paid_order(&ev("charge.refunded", APP, "42")), None);
        assert_eq!(
            paid_order(&ev("checkout.session.completed", "stitchfoundry", "42")),
            None
        );
        for bad in ["", "x", "4.5", "-", "99999999999999999999"] {
            assert_eq!(paid_order(&ev("checkout.session.completed", APP, bad)), None, "{bad}");
        }
        assert_eq!(paid_order(&serde_json::json!({})), None);
        assert_eq!(
            paid_order(&serde_json::json!({"type": "checkout.session.completed"})),
            None
        );
        let no_order = serde_json::json!({"type": "checkout.session.completed",
            "data": {"object": {"metadata": {"app": APP, "order": 42}}}});
        assert_eq!(paid_order(&no_order), None, "a number, not a string");
        let missing_order = serde_json::json!({"type": "checkout.session.completed",
            "data": {"object": {"metadata": {"app": APP}}}});
        assert_eq!(paid_order(&missing_order), None, "no order key");
    }
}
