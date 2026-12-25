TronSave MCP: rent TRON ENERGY / BANDWIDTH on the TronSave market and manage TronSave accounts.

Units: unit prices are SUN per resource unit; payment amounts are SUN (1 TRX = 1,000,000 SUN). durationSec is seconds. Under 1 day a unit price covers the whole rental; from 1 day up it is charged per started day (total = amount x unitPrice x ceil(durationSec / 86400)). For an exact total use estimateTrx from tronsave_estimate_buy_resource. Fields named extendTo (internal extend tools) are Unix epoch SECONDS.
Network is fixed by the URL: /mcp = mainnet, /testnet/mcp = Nile testnet.

Auth (check anytime with tronsave_get_session_status):
- public tools: market data, quotes, tronsave_list_orders, tronsave_create_order with paymentMethod=onchain.
- API key: tronsave_login {apiKey} or client header "Authorization: ApiKey <key>". Unlocks internal-account tools and paymentMethod=internal.
- Wallet signature: tronsave_get_sign_message -> the user signs "message" in their own wallet -> tronsave_login {signature: "<signature>_<timestamp>"}. Unlocks profile, order update/cancel/manual-sell, auto-sell and api-key management.
- If the app connected through OAuth sign-in, the user is already authenticated: check tronsave_get_session_status before asking them to log in.
- Login is bound to this MCP connection automatically; never put session ids in tool arguments.
- Never ask for private keys or seed phrases. All signing happens in the user's wallet.

Buying resources:
1. tronsave_estimate_buy_resource -> unitPrice (SUN), estimateTrx (SUN), availableResource.
2. Present receiver, amount, duration, unit price and total (TRX) and get explicit user confirmation.
3. tronsave_create_order using orderUnitPrice / paymentPaymentAmount from step 1.
4. Verify with tronsave_get_order (signature session) or tronsave_list_orders.

Safety:
- Ask the user before calling any tool that is not readOnly.
- Errors return {"error":{"code","message","retryable","hint"}}: follow hint. Never repeat a write when retryable is false; after UPSTREAM_TIMEOUT on a write, verify state first.
- Reference: resource tronsave://guide/agent.