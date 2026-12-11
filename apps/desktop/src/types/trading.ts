export type LimitOrderMode = 'local_signing' | 'server_authorized';
export type LimitOrderType = 'limit_buy' | 'limit_sell' | 'take_profit' | 'stop_loss' | 'oco_exit';
export type LimitOrderStatus =
  | 'open'
  | 'trigger_detected'
  | 'awaiting_local_signature'
  | 'submitted'
  | 'confirmed'
  | 'failed_retryable'
  | 'failed_permanent'
  | 'cancelled'
  | 'expired'
  | 'unknown';

export interface ServerAuthorizedConsent {
  user_pubkey: string;
  dedicated_wallet_pubkey: string;
  allowed_order_id: number;
  max_input_spend_atomic: number;
  min_output_atomic: number;
  allowed_pool: string;
  allowed_program: string;
  side: 'buy' | 'sell';
  expiry_timestamp: number;
  consent_token: string;
  revoked: boolean;
  created_at: number;
  allowed_provider?: ExecutionProvider;
}

export type ExecutionProvider = 'auto' | 'pumpswap' | 'jupiter';

export interface LimitOrder {
  order_id: number;
  user_pubkey: string;
  authorized_signer_pubkey?: string;
  execution_mode: LimitOrderMode;
  execution_provider?: ExecutionProvider;
  order_type: LimitOrderType;
  pool_address: string;
  base_mint: string;
  quote_mint: string;
  input_amount_atomic: number;
  target_price_fp?: string | number;
  minimum_output_atomic: number;
  tp_trigger_price_fp?: string | number;
  tp_min_output_atomic?: number;
  sl_trigger_price_fp?: string | number;
  sl_execution_floor_atomic?: number;
  slippage_bps: number;
  created_at: number;
  expiry_timestamp: number;
  status: LimitOrderStatus;
  last_attempt_at?: number;
  retry_count: number;
  max_retries: number;
  signature?: string;
  failure_reason?: string;
  consent_record?: ServerAuthorizedConsent;
}

export interface OrderSignatureRequest {
  order_id: number;
  execution_mode: LimitOrderMode;
  candidate: any;
  trigger_reason: string;
  quote_freshness_slot: number;
  candidate_expires_at: number;
}

export interface LimitOrderAuditEntry {
  timestamp_ms: number;
  wallet_pubkey: string;
  order_id: number;
  candidate_id?: string;
  action: 'signature_approved' | 'signature_rejected' | 'authority_revoked' | 'rate_limit_exceeded' | 'simulation_failed';
  reason: string;
}

export interface CreateLimitOrderRequest {
  user_pubkey: string;
  authorized_signer_pubkey?: string;
  execution_mode: LimitOrderMode;
  execution_provider?: ExecutionProvider;
  order_type: LimitOrderType;
  pool_address: string;
  base_mint: string;
  quote_mint: string;
  input_amount_atomic: number;
  target_price_fp?: string | number;
  minimum_output_atomic: number;
  tp_trigger_price_fp?: string | number;
  tp_min_output_atomic?: number;
  sl_trigger_price_fp?: string | number;
  sl_execution_floor_atomic?: number;
  slippage_bps: number;
  expiry_seconds: number;
  consent?: ServerAuthorizedConsent;
}



export interface TokenHolding {
  mint: string;
  symbol: string;
  name: string;
  imageUrl?: string;
  amount: number;
  decimals?: number;
  rawAmountAtomic?: string;
  avgBuyPriceSol: number;
  avgBuyPriceUsd: number;
  totalCostSol: number;
}

export interface TokenBalanceSummary {
  mint: string;
  amount_atomic: number;
  decimals: number;
  ui_amount: number;
  ui_amount_string: string;
}

export interface CompletedOrder {
  id: string;
  time: string;
  type: 'buy' | 'sell';
  symbol: string;
  mint: string;
  amountSol: number;
  amountTokens: number;
  rawAmountAtomic?: string;
  decimals?: number;
  priceSol: number;
  priceUsd: number;
  signature: string;
  realizedPnlUsd?: number;
  realizedPnlPct?: number;
  executionMs?: number;
}

export function formatTokenAmount(amount: number, decimals?: number): string {
  if (amount === 0 || isNaN(amount)) return '0';
  if (amount >= 1_000_000) {
    return amount.toLocaleString(undefined, { maximumFractionDigits: 2 });
  }
  if (amount >= 1) {
    return amount.toLocaleString(undefined, { maximumFractionDigits: 4 });
  }
  const maxDec = Math.min(Math.max(decimals ?? 6, 4), 9);
  return amount.toLocaleString(undefined, { maximumFractionDigits: maxDec });
}

export function formatExactTokenAmount(amount: number, decimals?: number): string {
  if (amount === 0 || isNaN(amount)) return '0';
  const dec = decimals ?? 6;
  return amount.toLocaleString(undefined, { minimumFractionDigits: 0, maximumFractionDigits: dec });
}

export function formatSolAmount(sol: number): string {
  if (sol === 0 || isNaN(sol)) return '0.0000';
  if (sol < 0.0001 && sol > 0) return sol.toFixed(6);
  return sol.toFixed(4);
}

export interface TradeIntent {
  api_version: number;
  intent_id: string;
  created_at: string;
  expires_at: string;
  last_valid_block_height: number;
  wallet_pubkey: string;
  side: 'buy' | 'sell';
  mint: string;
  route: any;
  input_amount_atomic: number;
  minimum_output_atomic: number;
  slippage_bps: number;
  fee: {
    rate_bps: number;
    basis: string;
    recipient: string;
    amount_atomic: number;
  };
  state_slot: number;
  unsigned_tx_base64: string;
}

export interface TradePreview {
  intent_id: string;
  side: 'buy' | 'sell';
  mint: string;
  route: any;
  input_amount_atomic: number;
  minimum_output_atomic: number;
  slippage_bps: number;
  platform_fee_atomic: number;
  platform_fee_recipient: string;
  compute_unit_limit: number;
  priority_fee_micro_lamports: number;
  total_sol_required: number;
  instructions_count: number;
  warnings: string[];
}

export interface WalletSummary {
  pubkey: string;
  label: string;
  is_default: boolean;
}

export interface DexRouteOption {
  dexId: string;
  dexLabel: string;
  pairAddress: string;
  liquidityUsd: number;
  priceUsd: number;
  priceSol: number;
  volume24h: number;
  isPrimary: boolean;
}

export interface RouteFeeBreakdown {
  venue_fee_bps?: number;
  venue_fee_atomic?: number;
  platform_fee_bps: number;
  platform_fee_atomic: number;
}

export interface RouteQuoteItem {
  source: string;
  venue: string;
  pool_address?: string;
  input_mint: string;
  output_mint: string;
  input_amount_atomic: number;
  gross_output_atomic?: number;
  net_output_atomic?: number;
  price_impact_pct?: number;
  venue_fee_bps?: number;
  platform_fee_atomic?: number;
  fee_breakdown?: RouteFeeBreakdown;
  state_slot?: number;
  quoted_at_unix_ms: number;
  status: string;
  error?: string;
  reason_unavailable?: string;
}

export interface DiscoveredPoolItem {
  dex_id: string;
  dex_label: string;
  pool_address: string;
  base_mint: string;
  quote_mint: string;
  liquidity_usd: number;
  volume_24h_usd: number;
  price_usd: number;
  passes_dust_filter: boolean;
  is_verified_on_chain?: boolean;
}

export interface RouteComparisonResponse {
  side: 'buy' | 'sell';
  mint: string;
  input_mint: string;
  output_mint: string;
  input_amount_atomic: number;
  platform_fee_bps: number;
  best_route_index?: number | null;
  runner_up_index?: number | null;
  output_difference_atomic?: number | null;
  recommendation_reason?: string | null;
  routes: RouteQuoteItem[];
  candidate_pools?: DiscoveredPoolItem[];
  min_liquidity_threshold_usd: number;
  min_volume_threshold_usd: number;
  execution_enabled: boolean;
  disclaimer: string;
}

export interface SwapAccountMetaSummary {
  pubkey: string;
  is_signer: boolean;
  is_writable: boolean;
  label?: string;
}

export interface SwapInstructionDetail {
  program_id: string;
  program_name: string;
  accounts: SwapAccountMetaSummary[];
  data_len: number;
  description: string;
}

export interface SwapCandidateSummary {
  instructions: SwapInstructionDetail[];
  program_ids: string[];
  writable_accounts: string[];
  signer_accounts: string[];
  compute_unit_limit: number;
  priority_fee_micro_lamports: number;
  platform_fee_bps: number;
  platform_fee_atomic: number;
  platform_fee_recipient: string;
  venue_fee_atomic?: number;
  estimated_rent_lamports: number;
  total_sol_required_atomic: number;
  tx_byte_size: number;
  quote_freshness_ms: number;
}

export interface HumanReadableReviewSummary {
  venue: string;
  side: string;
  input_display: string;
  estimated_output_display: string;
  minimum_output_display: string;
  slippage_display: string;
  platform_fee_display: string;
  venue_fee_display: string;
  jito_tip_display: string;
  platform_fee_recipient_verified: boolean;
  priority_fee_display: string;
  rent_cost_display: string;
  total_sol_estimated_display: string;
  transaction_size_bytes: number;
  quote_age_seconds: number;
  authorization_status: string;
}

export interface SwapValidationResult {
  is_valid: boolean;
  is_simulated: boolean;
  candidate_id: string;
  validation_errors: string[];
  validation_warnings: string[];
  simulation_units_consumed?: number;
  simulation_logs: string[];
  candidate_summary?: SwapCandidateSummary;
  review_summary: HumanReadableReviewSummary;
  candidate?: any;
}

export type SwapExecutionStatus = 'prepared' | 'signed' | 'submitted' | 'confirmed' | 'failed' | 'expired' | 'unknown';

export interface SwapSubmissionResult {
  status: SwapExecutionStatus;
  signature?: string;
  slot?: number;
  confirmations?: number;
  error?: string;
  logs?: string[];
  explorer_url?: string;
  blockhash_expired?: boolean;
}


export interface PrepareSwapRequest {
  wallet_pubkey: string;
  side: 'buy' | 'sell';
  input_mint: string;
  output_mint: string;
  input_amount_atomic: number;
  selected_route_source: string;
  venue: string;
  pool_address?: string;
  slippage_bps: number;
  expected_minimum_output_atomic: number;
  quoted_at_unix_ms: number;
  state_slot?: number;
  fee_tier?: string;
  priority_fee_micro_lamports?: number;
  jito_tip_lamports?: string;
}


export interface TokenItem {
  symbol: string;
  name: string;
  mint: string;
  decimals?: number;
  priceSol: number;
  priceUsd: number;
  mcapUsd: number;
  volume24h: number;
  totalLiquidity: number;
  change24h: number;
  progress: number;
  dexId: string;
  pairAddress: string;
  imageUrl?: string;
  routes: DexRouteOption[];
  poolCount: number;
}


// DEX display labels
