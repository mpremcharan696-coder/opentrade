import type { LimitOrder, OrderSignatureRequest, WalletSummary } from '../types/trading';

export interface OrdersScreenProps {
  limitOrders: LimitOrder[];
  ordersFilter: 'all' | 'open' | 'awaiting' | 'filled' | 'cancelled';
  setOrdersFilter: (f: 'all' | 'open' | 'awaiting' | 'filled' | 'cancelled') => void;
  activeWallet: WalletSummary | null;
  limitSignerUnlocked: boolean;
  limitOrdersError: string | null;
  handleLockLimitSigner: () => void;
  setLimitUnlockError: (err: string | null) => void;
  setLimitUnlockPassword: (pwd: string) => void;
  setShowLimitUnlockModal: (show: boolean) => void;
  activeLimitModeTab: 'local_signing' | 'server_authorized';
  setActiveLimitModeTab: (m: 'local_signing' | 'server_authorized') => void;
  isHeartbeatActive: boolean;
  pendingSignatureRequests: OrderSignatureRequest[];
  handleOpenLocalSignModal: (req: OrderSignatureRequest) => void;
  mode2DedicatedWallet: string;
  mode2BalanceSol: number;
  isProvisioningMode2: boolean;
  handleProvisionMode2Wallet: () => void;
  handleFetchMode2Audit: () => void;
  handleRevokeMode2Authority: () => void;
  setNewOrderError: (err: string | null) => void;
  setShowCreateOrderModal: (show: boolean) => void;
  handleCancelLimitOrder: (orderId: number) => void;
}

export function OrdersScreen({
  limitOrders,
  ordersFilter,
  setOrdersFilter,
  activeWallet,
  limitSignerUnlocked,
  limitOrdersError,
  handleLockLimitSigner,
  setLimitUnlockError,
  setLimitUnlockPassword,
  setShowLimitUnlockModal,
  activeLimitModeTab,
  setActiveLimitModeTab,
  isHeartbeatActive,
  pendingSignatureRequests,
  handleOpenLocalSignModal,
  mode2DedicatedWallet,
  mode2BalanceSol,
  isProvisioningMode2,
  handleProvisionMode2Wallet,
  handleFetchMode2Audit,
  handleRevokeMode2Authority,
  setNewOrderError,
  setShowCreateOrderModal,
  handleCancelLimitOrder,
}: OrdersScreenProps) {
    const filteredOrders = limitOrders.filter((o) => {
      if (ordersFilter === 'open') return o.status === 'open' || o.status === 'failed_retryable';
      if (ordersFilter === 'awaiting') return o.status === 'awaiting_local_signature';
      if (ordersFilter === 'filled') return o.status === 'confirmed';
      if (ordersFilter === 'cancelled') return o.status === 'cancelled' || o.status === 'expired' || o.status === 'failed_permanent';
      return true;
    });

    return (
      <div className="orders-screen">
        {/* Limit-Order Signer Session Status */}
        {activeWallet && (
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: '12px',
              padding: '10px 14px',
              marginBottom: '12px',
              borderRadius: '10px',
              border: `1px solid ${limitSignerUnlocked ? 'rgba(34, 197, 94, 0.35)' : 'rgba(245, 158, 11, 0.45)'}`,
              background: limitSignerUnlocked ? 'rgba(34, 197, 94, 0.08)' : 'rgba(245, 158, 11, 0.08)',
              fontSize: '12px',
            }}
          >
            <div>
              {limitSignerUnlocked ? (
                <span>ðŸ”“ Limit-order signer unlocked for live heartbeat &amp; signed requests.</span>
              ) : (
                <span>ðŸ”’ Limit-order signer locked. Unlock your keystore to sync orders &amp; receive Mode 1 triggers.</span>
              )}
              {limitOrdersError && (
                <div style={{ color: 'var(--accent-red)', fontSize: '11px', marginTop: '4px' }}>
                  âš ï¸ {limitOrdersError}
                </div>
              )}
            </div>
            {limitSignerUnlocked ? (
              <button
                className="order-action-btn"
                onClick={handleLockLimitSigner}
                style={{ whiteSpace: 'nowrap' }}
              >
                LOCK SIGNER
              </button>
            ) : (
              <button
                className="order-action-btn"
                onClick={() => {
                  setLimitUnlockError(null);
                  setLimitUnlockPassword('');
                  setShowLimitUnlockModal(true);
                }}
                style={{
                  whiteSpace: 'nowrap',
                  background: 'linear-gradient(135deg, #f59e0b 0%, #d97706 100%)',
                  color: '#000',
                  fontWeight: 700,
                }}
              >
                UNLOCK SIGNER
              </button>
            )}
          </div>
        )}
        {/* Mode Toggle */}
        <div className="orders-mode-toggle">
          <button
            className={`orders-mode-tab ${activeLimitModeTab === 'local_signing' ? 'active-mode1' : ''}`}
            onClick={() => setActiveLimitModeTab('local_signing')}
          >
            ðŸ›¡ï¸ Mode 1: Local Signing
          </button>
          <button
            className={`orders-mode-tab ${activeLimitModeTab === 'server_authorized' ? 'active-mode2' : ''}`}
            onClick={() => setActiveLimitModeTab('server_authorized')}
          >
            âš¡ Mode 2: Server-Authorized
          </button>
        </div>

        {/* Mode Banner */}
        {activeLimitModeTab === 'local_signing' ? (
          <div className="orders-mode-banner mode1-active">
            <div className="mode-banner-header">
              <div className="mode-banner-title">
                <div
                  className="mode-pulse-dot"
                  style={{
                    background: isHeartbeatActive ? 'var(--accent-green)' : '#f59e0b',
                    boxShadow: isHeartbeatActive ? '0 0 8px var(--accent-green)' : '0 0 8px #f59e0b'
                  }}
                />
                <span>Desktop Local Signer Â· {isHeartbeatActive ? 'Online & Active' : 'Idle / Paused'}</span>
              </div>
              <span style={{ fontSize: '10px', background: 'rgba(16, 185, 129, 0.12)', color: 'var(--accent-green)', padding: '2px 6px', borderRadius: '4px', fontWeight: 700 }}>
                CLIENT-HELD KEYS
              </span>
            </div>
            <div className="mode-banner-desc">
              Your private key stays on your machine. Server monitors pool triggers and notifies this app when ready. Orders automatically pause if your device sleeps or locks, and revalidate fresh pool quotes upon reconnect.
            </div>
            <div className="mode-banner-footer">
              <span style={{ color: isHeartbeatActive ? 'var(--accent-green)' : 'var(--accent-amber)', fontSize: '11px', fontWeight: 600 }}>
                â— Heartbeat: {isHeartbeatActive ? 'Live (8s interval)' : 'Paused (Device Sleeping or Offline)'}
              </span>
              <span style={{ color: 'var(--text-muted)' }}>Platform Fee: 20 bps (Treasury Verified)</span>
            </div>
          </div>
        ) : (
          <div className="orders-mode-banner mode2-active">
            <div className="mode-banner-header">
              <div className="mode-banner-title">
                <span style={{ color: '#c084fc' }}>ðŸ›¡ï¸ Server-Authorized Isolated Signer</span>
              </div>
              <span style={{ fontSize: '10px', background: 'rgba(168, 85, 247, 0.15)', color: '#c084fc', padding: '2px 6px', borderRadius: '4px', fontWeight: 700 }}>
                DEDICATED SUB-WALLET ONLY
              </span>
            </div>
            <div className="mode-banner-desc">
              Executes unattended while your laptop is closed. Strictly restricted to a dedicated sub-wallet with capped spend, minimum slippage floors, and PumpSwap allowlists. Your primary wallet is never accessed.
            </div>
            <div className="mode-banner-footer">
              <div>
                <span style={{ color: 'var(--text-muted)' }}>Trading Sub-Wallet: </span>
                <span style={{ fontFamily: 'var(--font-mono)', fontWeight: 600 }}>
                  {mode2DedicatedWallet.slice(0, 4)}â€¦{mode2DedicatedWallet.slice(-4)}
                </span>
                <span style={{ marginLeft: '6px', color: '#c084fc', fontWeight: 600 }}>({mode2BalanceSol} SOL)</span>
              </div>
              <div style={{ display: 'flex', gap: '6px' }}>
                <button
                  className="order-action-btn"
                  onClick={handleProvisionMode2Wallet}
                  disabled={isProvisioningMode2}
                  style={{
                    fontSize: '10px',
                    padding: '2px 8px',
                    background: 'rgba(168, 85, 247, 0.2)',
                    border: '1px solid rgba(168, 85, 247, 0.4)',
                    color: '#c084fc',
                    borderRadius: '4px',
                    cursor: isProvisioningMode2 ? 'not-allowed' : 'pointer',
                    fontWeight: 600,
                  }}
                  title="Provision a new dedicated sub-wallet with KMS envelope encryption"
                >
                  {isProvisioningMode2 ? 'Provisioningâ€¦' : '+ Provision Sub-Wallet'}
                </button>
                <button className="revoke-authority-btn" onClick={handleRevokeMode2Authority} title="Emergency Kill Switch">
                  Emergency Kill Switch
                </button>
                <button
                  className="order-action-btn cancel"
                  onClick={handleFetchMode2Audit}
                  style={{ fontSize: '10px', padding: '2px 8px' }}
                >
                  Audit Log
                </button>
              </div>
            </div>
          </div>
        )}

        {/* Pending Local Signature Banner */}
        {activeLimitModeTab === 'local_signing' && pendingSignatureRequests.length > 0 && (
          <div style={{
            background: 'linear-gradient(135deg, rgba(168, 85, 247, 0.2) 0%, rgba(124, 58, 237, 0.1) 100%)',
            border: '1px solid rgba(168, 85, 247, 0.5)',
            borderRadius: 'var(--radius-md)',
            padding: '12px 14px',
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            boxShadow: '0 0 16px rgba(168, 85, 247, 0.2)'
          }}>
            <div>
              <div style={{ fontWeight: 700, fontSize: '12px', color: '#e9d5ff', display: 'flex', alignItems: 'center', gap: '6px' }}>
                <span>âš¡ {pendingSignatureRequests.length} Order Trigger Met &amp; Ready to Sign!</span>
              </div>
              <div style={{ fontSize: '11px', color: '#d8b4fe', marginTop: '2px' }}>
                Awaiting local signature. Review the verified trade candidate and sign locally.
              </div>
            </div>
            <button
              className="order-action-btn sign-now"
              onClick={() => handleOpenLocalSignModal(pendingSignatureRequests[0])}
              style={{ padding: '6px 12px', fontSize: '11px' }}
            >
              Review &amp; Sign Locally âœï¸
            </button>
          </div>
        )}

        {/* Actions Bar */}
        <div className="orders-action-bar">
          <div style={{ display: 'flex', gap: '4px' }}>
            {(['all', 'open', 'awaiting', 'filled', 'cancelled'] as const).map((filter) => (
              <button
                key={filter}
                className={`holding-tab-btn ${ordersFilter === filter ? 'active' : ''}`}
                onClick={() => setOrdersFilter(filter)}
                style={{ padding: '4px 8px', fontSize: '11px', textTransform: 'capitalize' }}
              >
                {filter}
              </button>
            ))}
          </div>
          <button
            className="create-order-trigger-btn"
            onClick={() => {
              setNewOrderError(null);
              setShowCreateOrderModal(true);
            }}
          >
            <span>+ New Limit Order</span>
          </button>
        </div>

        {/* Orders List */}
        {filteredOrders.length === 0 ? (
          <div className="empty-state-card" style={{ padding: '32px 16px' }}>
            <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="var(--text-dim)" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" style={{ marginBottom: '8px' }}>
              <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/>
              <polyline points="14 2 14 8 20 8"/>
            </svg>
            <div className="empty-state-title">No limit orders found</div>
            <div className="empty-state-desc">
              Create a Limit Buy, Limit Sell, Take Profit, Stop Loss, or linked OCO order.
            </div>
          </div>
        ) : (
          <div className="limit-orders-list">
            {filteredOrders.map((order) => {
              const isBuy = order.order_type === 'limit_buy';
              const typeClass = isBuy
                ? 'buy'
                : order.order_type === 'take_profit'
                ? 'tp'
                : order.order_type === 'stop_loss'
                ? 'sl'
                : order.order_type === 'oco_exit'
                ? 'oco'
                : 'sell';
              const isAwaitingSig = order.status === 'awaiting_local_signature';
              const matchingSigReq = pendingSignatureRequests.find((r) => r.order_id === order.order_id);

              return (
                <div
                  key={order.order_id}
                  className={`limit-order-card ${isAwaitingSig ? 'awaiting-sig' : ''}`}
                >
                  <div className="order-card-top">
                    <div style={{ display: 'flex', alignItems: 'center', gap: '6px' }}>
                      <span className={`order-type-badge ${typeClass}`}>
                        {order.order_type.replace('_', ' ')}
                      </span>
                      <span style={{ fontSize: '10px', color: 'var(--text-muted)' }}>
                        #{order.order_id} Â· {order.execution_mode === 'local_signing' ? 'Local' : 'Server-Auth'}
                      </span>
                    </div>
                    <span className={`status-pill ${order.status}`}>
                      â— {order.status.replace(/_/g, ' ')}
                    </span>
                  </div>

                  <div className="order-card-details">
                    <div>
                      <div className="order-detail-label">Asset / Pool</div>
                      <div className="order-detail-val" title={`Mint: ${order.base_mint}`}>
                        {order.base_mint.slice(0, 4)}â€¦{order.base_mint.slice(-4)}
                      </div>
                    </div>
                    <div>
                      <div className="order-detail-label">{isBuy ? 'SOL Budget' : 'Token Amount'}</div>
                      <div className="order-detail-val">
                        {isBuy
                          ? `${(order.input_amount_atomic / 1e9).toFixed(4)} SOL`
                          : `${(order.input_amount_atomic / 1e6).toLocaleString()} units`}
                      </div>
                    </div>

                    {order.target_price_fp && (
                      <div>
                        <div className="order-detail-label">Target Trigger Price</div>
                        <div className="order-detail-val">
                          {(Number(order.target_price_fp) / 1e9).toFixed(9)} SOL
                        </div>
                      </div>
                    )}

                    {order.tp_trigger_price_fp && (
                      <div>
                        <div className="order-detail-label">Take Profit Target</div>
                        <div className="order-detail-val" style={{ color: 'var(--accent-cyan)' }}>
                          {(Number(order.tp_trigger_price_fp) / 1e9).toFixed(9)} SOL
                        </div>
                      </div>
                    )}

                    {order.sl_trigger_price_fp && (
                      <div>
                        <div className="order-detail-label">Stop-Loss Trigger</div>
                        <div className="order-detail-val" style={{ color: 'var(--accent-amber)' }}>
                          {(Number(order.sl_trigger_price_fp) / 1e9).toFixed(9)} SOL
                        </div>
                      </div>
                    )}

                    {order.sl_execution_floor_atomic && (
                      <div>
                        <div className="order-detail-label">SL Decoupled Floor</div>
                        <div className="order-detail-val" style={{ color: 'var(--accent-red)' }}>
                          {(order.sl_execution_floor_atomic / 1e9).toFixed(4)} SOL (Reverts if breached)
                        </div>
                      </div>
                    )}

                    <div>
                      <div className="order-detail-label">Platform Fee</div>
                      <div className="order-detail-val" style={{ color: 'var(--accent-green)' }}>
                        20 bps (Treasury)
                      </div>
                    </div>

                    <div>
                      <div className="order-detail-label">Retries / Max</div>
                      <div className="order-detail-val">
                        {order.retry_count} / {order.max_retries}
                      </div>
                    </div>
                  </div>

                  <div className="order-card-actions">
                    {order.signature && (
                      <a
                        href={`https://solscan.io/tx/${order.signature}`}
                        target="_blank"
                        rel="noreferrer"
                        className="order-action-btn"
                        style={{ color: 'var(--accent-green)', textDecoration: 'none' }}
                      >
                        Solscan â†—
                      </a>
                    )}
                    {isAwaitingSig && matchingSigReq && (
                      <button
                        className="order-action-btn sign-now"
                        onClick={() => handleOpenLocalSignModal(matchingSigReq)}
                      >
                        Sign Locally Now âœï¸
                      </button>
                    )}
                    {(order.status === 'open' || order.status === 'failed_retryable' || order.status === 'awaiting_local_signature') && (
                      <button
                        className="order-action-btn cancel"
                        onClick={() => handleCancelLimitOrder(order.order_id)}
                      >
                        Cancel
                      </button>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>
    );
}
