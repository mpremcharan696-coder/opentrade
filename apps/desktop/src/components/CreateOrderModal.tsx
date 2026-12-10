import type { LimitOrderMode, LimitOrderType, TokenHolding } from '../types/trading';

export interface CreateOrderModalProps {
  holdings: TokenHolding[];
  showCreateOrderModal: boolean;
  setShowCreateOrderModal: (show: boolean) => void;
  newOrderMode: LimitOrderMode;
  setNewOrderMode: (m: LimitOrderMode) => void;
  newOrderType: LimitOrderType;
  setNewOrderType: (t: LimitOrderType) => void;
  newOrderMint: string;
  setNewOrderMint: (s: string) => void;
  newOrderPool: string;
  setNewOrderPool: (s: string) => void;
  newOrderInputAmount: string;
  setNewOrderInputAmount: (s: string) => void;
  newOrderTargetPrice: string;
  setNewOrderTargetPrice: (s: string) => void;
  newOrderMinOutput: string;
  setNewOrderMinOutput: (s: string) => void;
  newOrderTpPrice: string;
  setNewOrderTpPrice: (s: string) => void;
  newOrderTpMinOutput: string;
  setNewOrderTpMinOutput: (s: string) => void;
  newOrderSlTriggerPrice: string;
  setNewOrderSlTriggerPrice: (s: string) => void;
  newOrderSlFloorOutput: string;
  setNewOrderSlFloorOutput: (s: string) => void;
  newOrderSlippageBps: number;
  setNewOrderSlippageBps: (n: number) => void;
  newOrderExpiryHours: number;
  setNewOrderExpiryHours: (n: number) => void;
  newOrderConsentConfirmed: boolean;
  setNewOrderConsentConfirmed: (b: boolean) => void;
  newOrderError: string | null;
  isCreatingOrder: boolean;
  mode2DedicatedWallet: string;
  handleCreateLimitOrder: () => void;
}

export function CreateOrderModal({
  holdings,
  showCreateOrderModal,
  setShowCreateOrderModal,
  newOrderMode,
  setNewOrderMode,
  newOrderType,
  setNewOrderType,
  newOrderMint,
  setNewOrderMint,
  newOrderPool,
  setNewOrderPool,
  newOrderInputAmount,
  setNewOrderInputAmount,
  newOrderTargetPrice,
  setNewOrderTargetPrice,
  newOrderMinOutput,
  setNewOrderMinOutput,
  newOrderTpPrice,
  setNewOrderTpPrice,
  newOrderTpMinOutput,
  setNewOrderTpMinOutput,
  newOrderSlTriggerPrice,
  setNewOrderSlTriggerPrice,
  newOrderSlFloorOutput,
  setNewOrderSlFloorOutput,
  newOrderSlippageBps,
  setNewOrderSlippageBps,
  newOrderExpiryHours,
  setNewOrderExpiryHours,
  newOrderConsentConfirmed,
  setNewOrderConsentConfirmed,
  newOrderError,
  isCreatingOrder,
  mode2DedicatedWallet,
  handleCreateLimitOrder,
}: CreateOrderModalProps) {
    if (!showCreateOrderModal) return null;

    const isBuy = newOrderType === 'limit_buy';
    const isStopLoss = newOrderType === 'stop_loss';
    const isOco = newOrderType === 'oco_exit';
    const isTp = newOrderType === 'take_profit';

    return (
      <div className="modal-backdrop">
        <div className="modal-content" style={{ width: '480px', maxHeight: '90vh', overflowY: 'auto' }}>
          <div className="modal-header">
            <span className="modal-title">New Limit Order</span>
            <span className="modal-badge">
              {newOrderMode === 'local_signing' ? 'MODE 1: LOCAL' : 'MODE 2: SERVER'}
            </span>
          </div>

          {/* Mode Selector */}
          <div style={{ marginBottom: '14px' }}>
            <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '6px' }}>
              Execution Mode
            </label>
            <div className="orders-mode-toggle">
              <button
                type="button"
                className={`orders-mode-tab ${newOrderMode === 'local_signing' ? 'active-mode1' : ''}`}
                onClick={() => setNewOrderMode('local_signing')}
              >
                ðŸ›¡ï¸ Local Signing (Primary Wallet)
              </button>
              <button
                type="button"
                className={`orders-mode-tab ${newOrderMode === 'server_authorized' ? 'active-mode2' : ''}`}
                onClick={() => setNewOrderMode('server_authorized')}
              >
                âš¡ Server-Authorized (Sub-Wallet)
              </button>
            </div>
            <div style={{ fontSize: '10px', color: 'var(--text-dim)', marginTop: '4px' }}>
              {newOrderMode === 'local_signing'
                ? 'Your private key never leaves your computer. App must be running and unlocked when trigger hits.'
                : 'Server executes unattended with a dedicated trading sub-wallet. Primary wallet is never accessed.'}
            </div>
          </div>

          {/* Order Type Selector */}
          <div style={{ marginBottom: '14px' }}>
            <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '6px' }}>
              Order Type
            </label>
            <div style={{ display: 'grid', gridTemplateColumns: 'repeat(5, 1fr)', gap: '4px' }}>
              {(
                [
                  { type: 'limit_buy', label: 'Buy' },
                  { type: 'limit_sell', label: 'Sell' },
                  { type: 'take_profit', label: 'TP' },
                  { type: 'stop_loss', label: 'SL' },
                  { type: 'oco_exit', label: 'OCO' },
                ] as const
              ).map((item) => (
                <button
                  key={item.type}
                  type="button"
                  className={`holding-tab-btn ${newOrderType === item.type ? 'active' : ''}`}
                  onClick={() => setNewOrderType(item.type)}
                  style={{ padding: '6px 2px', fontSize: '11px', textAlign: 'center' }}
                >
                  {item.label}
                </button>
              ))}
            </div>
          </div>

          {/* Target Token Mint & Quick Fill from Holdings */}
          <div style={{ marginBottom: '12px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '4px' }}>
              <label style={{ fontSize: '11px', color: 'var(--text-muted)' }}>Target Token Mint</label>
              {holdings.length > 0 && (
                <span style={{ fontSize: '10px', color: 'var(--accent-green)', cursor: 'pointer' }}
                  onClick={() => {
                    setNewOrderMint(holdings[0].mint);
                  }}
                >
                  Use {holdings[0].symbol}
                </span>
              )}
            </div>
            <input
              type="text"
              className="trade-input"
              value={newOrderMint}
              onChange={(e) => setNewOrderMint(e.target.value.trim())}
              placeholder="Base SPL Mint address"
              style={{ width: '100%', fontSize: '11px' }}
            />
          </div>

          {/* PumpSwap Pool Address */}
          <div style={{ marginBottom: '12px' }}>
            <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
              PumpSwap AMM Pool Address
            </label>
            <input
              type="text"
              className="trade-input"
              value={newOrderPool}
              onChange={(e) => setNewOrderPool(e.target.value.trim())}
              placeholder="PumpSwap pool address"
              style={{ width: '100%', fontSize: '11px' }}
            />
          </div>

          {/* Input Amount */}
          <div style={{ marginBottom: '12px' }}>
            <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
              {isBuy ? 'Input SOL Budget' : 'Token Quantity to Sell'}
            </label>
            <div style={{ display: 'flex', gap: '8px' }}>
              <input
                type="number"
                step="any"
                className="trade-input"
                value={newOrderInputAmount}
                onChange={(e) => setNewOrderInputAmount(e.target.value)}
                placeholder={isBuy ? '0.1 SOL' : '100000 tokens'}
                style={{ flex: 1 }}
              />
              <span style={{ alignSelf: 'center', fontSize: '12px', fontWeight: 600 }}>
                {isBuy ? 'SOL' : 'Tokens'}
              </span>
            </div>
          </div>

          {/* Trigger Condition based on Order Type */}
          {(newOrderType === 'limit_buy' || newOrderType === 'limit_sell') && (
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '8px', marginBottom: '12px' }}>
              <div>
                <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
                  Limit Trigger Price (SOL)
                </label>
                <input
                  type="number"
                  step="any"
                  className="trade-input"
                  value={newOrderTargetPrice}
                  onChange={(e) => setNewOrderTargetPrice(e.target.value)}
                  placeholder="e.g. 0.00000085"
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
                  Min Output Floor ({isBuy ? 'Tokens' : 'SOL'})
                </label>
                <input
                  type="number"
                  step="any"
                  className="trade-input"
                  value={newOrderMinOutput}
                  onChange={(e) => setNewOrderMinOutput(e.target.value)}
                  placeholder="Minimum output"
                  style={{ width: '100%' }}
                />
              </div>
            </div>
          )}

          {(isTp || isOco) && (
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '8px', marginBottom: '12px' }}>
              <div>
                <label style={{ fontSize: '11px', color: 'var(--accent-cyan)', display: 'block', marginBottom: '4px' }}>
                  TP Trigger Price (SOL)
                </label>
                <input
                  type="number"
                  step="any"
                  className="trade-input"
                  value={newOrderTpPrice}
                  onChange={(e) => setNewOrderTpPrice(e.target.value)}
                  placeholder="e.g. 0.00000150"
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
                  TP Min Output (Atomic)
                </label>
                <input
                  type="number"
                  step="any"
                  className="trade-input"
                  value={newOrderTpMinOutput}
                  onChange={(e) => setNewOrderTpMinOutput(e.target.value)}
                  placeholder="e.g. 200000000"
                  style={{ width: '100%' }}
                />
              </div>
            </div>
          )}

          {(isStopLoss || isOco) && (
            <div style={{ background: 'rgba(245, 158, 11, 0.06)', border: '1px solid rgba(245, 158, 11, 0.25)', borderRadius: 'var(--radius-sm)', padding: '10px', marginBottom: '12px' }}>
              <div style={{ fontSize: '11px', fontWeight: 700, color: 'var(--accent-amber)', marginBottom: '4px' }}>
                ðŸ›¡ï¸ Stop-Loss Decoupling Safeguard
              </div>
              <div style={{ fontSize: '10px', color: 'var(--text-muted)', marginBottom: '8px', lineHeight: 1.3 }}>
                Trigger price determines when execution begins. The execution floor protects your capital: if price drops during execution and real proceeds fall below this floor, the swap safely reverts and leaves the order open.
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '8px' }}>
                <div>
                  <label style={{ fontSize: '10px', color: 'var(--accent-amber)', display: 'block', marginBottom: '2px' }}>
                    Stop Trigger Price (SOL)
                  </label>
                  <input
                    type="number"
                    step="any"
                    className="trade-input"
                    value={newOrderSlTriggerPrice}
                    onChange={(e) => setNewOrderSlTriggerPrice(e.target.value)}
                    placeholder="e.g. 0.00000065"
                    style={{ width: '100%' }}
                  />
                </div>
                <div>
                  <label style={{ fontSize: '10px', color: 'var(--accent-red)', display: 'block', marginBottom: '2px' }}>
                    Decoupled Floor (SOL)
                  </label>
                  <input
                    type="number"
                    step="any"
                    className="trade-input"
                    value={newOrderSlFloorOutput}
                    onChange={(e) => setNewOrderSlFloorOutput(e.target.value)}
                    placeholder="e.g. 0.07"
                    style={{ width: '100%' }}
                  />
                </div>
              </div>
            </div>
          )}

          {/* Slippage & Expiration */}
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '8px', marginBottom: '12px' }}>
            <div>
              <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
                Slippage (BPS)
              </label>
              <input
                type="number"
                className="trade-input"
                value={newOrderSlippageBps}
                onChange={(e) => setNewOrderSlippageBps(parseInt(e.target.value) || 50)}
                style={{ width: '100%' }}
              />
            </div>
            <div>
              <label style={{ fontSize: '11px', color: 'var(--text-muted)', display: 'block', marginBottom: '4px' }}>
                Expiry (Hours)
              </label>
              <input
                type="number"
                className="trade-input"
                value={newOrderExpiryHours}
                onChange={(e) => setNewOrderExpiryHours(parseInt(e.target.value) || 24)}
                style={{ width: '100%' }}
              />
            </div>
          </div>

          {/* Mode 2 Consent Checkbox */}
          {newOrderMode === 'server_authorized' && (
            <div style={{ background: 'rgba(168, 85, 247, 0.08)', border: '1px solid rgba(168, 85, 247, 0.3)', borderRadius: 'var(--radius-sm)', padding: '10px', marginBottom: '12px' }}>
              <label style={{ display: 'flex', alignItems: 'flex-start', gap: '8px', cursor: 'pointer', fontSize: '11px' }}>
                <input
                  type="checkbox"
                  checked={newOrderConsentConfirmed}
                  onChange={(e) => setNewOrderConsentConfirmed(e.target.checked)}
                  style={{ marginTop: '2px' }}
                />
                <span style={{ color: '#e9d5ff', lineHeight: 1.4 }}>
                  I explicitly authorize the server signer to execute swaps strictly matching this order using the isolated trading sub-wallet ({mode2DedicatedWallet.slice(0, 4)}â€¦{mode2DedicatedWallet.slice(-4)}). Primary wallet keys are never used.
                </span>
              </label>
            </div>
          )}

          {/* Fee Disclosure */}
          <div style={{ background: 'var(--bg-secondary)', padding: '8px 10px', borderRadius: 'var(--radius-sm)', fontSize: '11px', color: 'var(--text-muted)', marginBottom: '14px' }}>
            <div>â— Platform Treasury Fee: <strong>20 bps (0.20%)</strong></div>
            <div>â— Protocol AMM Fee: <strong>~25 bps (PumpSwap)</strong></div>
          </div>

          {newOrderError && (
            <div style={{ color: 'var(--accent-red)', fontSize: '11px', marginBottom: '12px' }}>
              âš ï¸ {newOrderError}
            </div>
          )}

          <div className="modal-actions">
            <button
              className="modal-btn-cancel"
              onClick={() => setShowCreateOrderModal(false)}
              disabled={isCreatingOrder}
            >
              CANCEL
            </button>
            <button
              className="modal-btn-confirm"
              onClick={handleCreateLimitOrder}
              disabled={isCreatingOrder}
            >
              {isCreatingOrder ? 'SUBMITTING...' : 'CREATE ORDER'}
            </button>
          </div>
        </div>
      </div>
    );
}
