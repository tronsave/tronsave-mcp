# TronSave MCP — Agent Guide

{{INSTRUCTIONS}}

## Tool map

| Goal | Tool | Auth |
|---|---|---|
| Check who I am / what is unlocked | `tronsave_get_session_status` | public |
| Price & availability for a buy | `tronsave_estimate_buy_resource` | public |
| Lowest unit price | `tronsave_get_min_price` | public |
| Market depth | `tronsave_list_order_books` | public |
| Browse orders / my orders | `tronsave_list_orders` (`isOnlyMyOrder` needs signature) | public |
| Extension discovery | `tronsave_list_extendable_delegates` | public |
| Buy resources | `tronsave_create_order` | public (onchain) / api key (internal) |
| Login / logout | `tronsave_get_sign_message`, `tronsave_login`, `tronsave_logout` | public |
| One order snapshot | `tronsave_get_order` | signature |
| Update / cancel / manual sell | `tronsave_update_order`, `tronsave_cancel_order`, `tronsave_sell_order_manual` | signature |
| Profile, permissions, auto-sell | `tronsave_get_user_info`, `tronsave_get_user_permissions`, `tronsave_get_user_auto_setting`, `tronsave_register_auto_sell`, `tronsave_update_auto_sell_setting` | signature |
| API keys, auto-buy rules | `tronsave_generate_api_key`, `tronsave_revoke_api_key`, `tronsave_delete_auto_buy_setting` | signature |
| Internal balance & deposit | `tronsave_get_internal_account`, `tronsave_get_deposit_address` | api key |
| Internal quote / buy / history | `tronsave_internal_order_estimate`, `tronsave_internal_order_create`, `tronsave_internal_order_history`, `tronsave_internal_order_details`, `tronsave_internal_order_book` | api key |
| Extend delegations | `tronsave_internal_extend_delegates` then `tronsave_internal_create_extend_request` | api key |
| Market overview, protocol parameters, price grid | `tronsave_get_market_overview`, `tronsave_get_system_info`, `tronsave_get_price_table` | public |
| How would this buy be filled / extendable receivers / any address's resources | `tronsave_suggest_create_order`, `tronsave_list_extendable_receivers`, `tronsave_get_account_resources` | public |
| Flash unstake market and estimate | `tronsave_list_flash_unstake_orders`, `tronsave_estimate_flash_unstake` | public |
| Seller earnings and delegations | `tronsave_get_seller_stats`, `tronsave_list_delegations` | signature |
| Auto-buy rules | `tronsave_list_auto_buy_settings`, `tronsave_create_auto_buy_setting`, `tronsave_update_auto_buy_setting` | signature |
| Notifications, Telegram alerts | `tronsave_list_notifications`, `tronsave_mark_notifications_read`, `tronsave_get_telegram_notify_setting`, `tronsave_update_telegram_notify_setting` | signature |
| Referral, agency bot, internal ledger, my flash unstake | `tronsave_get_referral`, `tronsave_get_agency_bot`, `tronsave_list_internal_transactions`, `tronsave_get_flash_unstake_request` | signature |
| Buy for many receivers | `tronsave_bulk_create_internal_orders` (paymentAmount must match the total payout within 2%) | signature + internal balance |

## Payment methods for `tronsave_create_order`

- `internal`: debits the TronSave internal balance of the API key. Top up via `tronsave_get_deposit_address` (TRX only, minimum 10 TRX).
- `onchain`: the user's wallet signs a TRX transfer of `paymentPaymentAmount` SUN to `systemDepositAddress` (from the estimate) and the signed transaction object is passed as `paymentSignedTx`. Never fabricate or edit a signed transaction.

## Error codes

| Code | Meaning | What to do |
|---|---|---|
| `SESSION_REQUIRED` | Tool needs auth | Log in (see hint) and retry |
| `INVALID_SESSION_TYPE` | Needs wallet signature, have api key | Do signature login |
| `API_KEY_SESSION_REQUIRED` | Needs internal API key | Api-key login or header |
| `INVALID_API_KEY`, `INVALID_SIGNATURE`, `SIGNATURE_EXPIRED` | Credentials rejected | Fix credentials / re-sign |
| `UPSTREAM_UNAUTHORIZED` | TronSave rejected the session | Re-login |
| `GRAPHQL_ERROR`, `REST_ERROR` | Business rule rejected the request | Read message, fix inputs |
| `UPSTREAM_TIMEOUT`, `UPSTREAM_UNREACHABLE`, `UPSTREAM_UNAVAILABLE` | TronSave slow/down | Reads: retry later. Writes: verify state first |
| `INTERNAL_ERROR` | Unexpected | Report to user |

Input validation failures are returned as tool errors that start with "Input validation error"; fix the arguments to match the tool's inputSchema.
