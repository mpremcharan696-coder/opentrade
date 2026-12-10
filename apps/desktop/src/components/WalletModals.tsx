import {
  formatExactTokenAmount,
  formatSolAmount,
  type TokenHolding,
  type WalletSummary,
} from '../types/trading';

export interface ReceiveModalProps {
  show: boolean;
  activeWallet: WalletSummary | null;
  copySuccess: boolean;
  onClose: () => void;
  onCopyWallet: () => void;
}

export function ReceiveModal({
  show,
  activeWallet,
  copySuccess,
  onClose,
  onCopyWallet,
}: ReceiveModalProps) {
  if (!show || !activeWallet) return null;

  return (
    <div className="modal-backdrop">
      <div className="modal-content" style={{ width: '380px', textAlign: 'center' }}>
        <div className="modal-header">
          <span className="modal-title">Receive Solana &amp; Tokens</span>
          <span className="modal-badge">SOL / SPL</span>
        </div>

        <div
          style={{
            margin: '16px auto',
            width: '160px',
            height: '160px',
            background: '#ffffff',
            borderRadius: '12px',
            padding: '12px',
            display: 'flex',
            flexDirection: 'column',
            alignItems: 'center',
            justifyContent: 'center',
            boxShadow: '0 8px 24px rgba(0, 0, 0, 0.4)',
          }}
        >
          <svg width="136" height="136" viewBox="0 0 29 29" shapeRendering="crispEdges">
            <path
              fill="#000000"
              d="M0 0h7v7H0zm2 2v3h3V2zm7 0h2v1H9zm3 0h1v1h-1zm2 0h1v3h-1zm3 0h1v1h-1zm2 0h7v7h-7zm2 2v3h3V2zM7 9h1v1H7zm3 0h1v1h-1zm2 0h1v2h-1zm3 0h2v1h-2zm4 0h1v1h-1zm-9 2h2v1h-2zm3 0h2v1h-2zm5 0h2v2h-2zm-7 2h1v1h-1zm2 0h1v1h-1zm-8 1h1v2H6zm2 0h2v1H8zm5 0h1v1h-1zm3 0h1v1h-1zm-9 2h1v1H7zm3 0h1v1h-1zm5 0h1v1h-1zm4 0h1v1h-1zm-8 2h1v1H8zm2 0h2v1h-2zm4 0h1v2h-1zm-8 2h1v1H8zm4 0h1v1h-1zm-6 1h1v1H6zm14 0h1v1h-1zm-18 2h7v7H2zm2 2v3h3v-3zm7 0h1v1H9zm2 0h2v2h-2zm3 0h1v1h-1zm2 0h1v2h-1zm4 0h1v1h-1zm2 0h1v1h-1zm-7 2h1v1h-1zm2 0h2v1h-2zm-8 1h2v1H7zm11 0h1v1h-1zm3 0h1v2h-1zm-8 1h1v1h-1zm2 0h1v1h-1zm-5 1h2v1H7zm8 0h1v1h-1z"
            />
          </svg>
        </div>

        <div style={{ fontSize: '11px', color: 'var(--text-muted)', marginBottom: '8px' }}>
          Your Solana Public Key:
        </div>

        <div
          style={{
            background: 'var(--bg-primary)',
            padding: '10px',
            borderRadius: 'var(--radius-md)',
            fontFamily: 'var(--font-mono)',
            fontSize: '11px',
            color: 'var(--text-main)',
            wordBreak: 'break-all',
            marginBottom: '16px',
            border: '1px solid var(--border-subtle)',
          }}
        >
          {activeWallet.pubkey}
        </div>

        <div className="modal-actions" style={{ justifyContent: 'center', gap: '8px' }}>
          <button className="modal-btn-cancel" onClick={onClose}>
            CLOSE
          </button>
          <button className="modal-btn-confirm" onClick={onCopyWallet}>
            {copySuccess ? '✓ COPIED!' : 'COPY ADDRESS'}
          </button>
        </div>
      </div>
    </div>
  );
}

export interface SendModalProps {
  show: boolean;
  activeWallet: WalletSummary | null;
  sendAsset: string;
  setSendAsset: (asset: string) => void;
  holdings: TokenHolding[];
  walletBalance: number;
  sendRecipient: string;
  setSendRecipient: (addr: string) => void;
  sendAmount: string;
  setSendAmount: (amount: string) => void;
  isDemoMode: boolean;
  sendPassword: string;
  setSendPassword: (pwd: string) => void;
  sendError: string | null;
  isSending: boolean;
  onClose: () => void;
  onConfirmSend: () => void;
}

export function SendModal({
  show,
  activeWallet,
  sendAsset,
  setSendAsset,
  holdings,
  walletBalance,
  sendRecipient,
  setSendRecipient,
  sendAmount,
  setSendAmount,
  isDemoMode,
  sendPassword,
  setSendPassword,
  sendError,
  isSending,
  onClose,
  onConfirmSend,
}: SendModalProps) {
  if (!show || !activeWallet) return null;

  const isSendingSol = sendAsset === 'SOL';
  const heldToken = holdings.find((h) => h.mint === sendAsset);
  const maxAvailable = isSendingSol
    ? Math.max(0, walletBalance - 0.005)
    : heldToken
      ? heldToken.amount
      : 0;

  return (
    <div className="modal-backdrop">
      <div className="modal-content" style={{ width: '420px' }}>
        <div className="modal-header">
          <span className="modal-title">Send Crypto</span>
          <span className="modal-badge">LOCAL SIGNING</span>
        </div>

        <div style={{ marginBottom: '12px' }}>
          <label
            style={{
              display: 'block',
              fontSize: '11px',
              color: 'var(--text-muted)',
              marginBottom: '4px',
            }}
          >
            SELECT ASSET
          </label>
          <select
            className="route-selector"
            value={sendAsset}
            onChange={(e) => setSendAsset(e.target.value)}
          >
            <option value="SOL">SOL — Balance: {formatSolAmount(walletBalance)} SOL</option>
            {holdings.map((h) => (
              <option key={h.mint} value={h.mint}>
                {h.symbol} ({h.name}) — Balance:{' '}
                {formatExactTokenAmount(h.amount, h.decimals)} {h.symbol}
              </option>
            ))}
          </select>
        </div>

        <div style={{ marginBottom: '12px' }}>
          <label
            style={{
              display: 'block',
              fontSize: '11px',
              color: 'var(--text-muted)',
              marginBottom: '4px',
            }}
          >
            RECIPIENT SOLANA ADDRESS
          </label>
          <input
            type="text"
            className="input-field"
            placeholder="Base58 Solana public key..."
            value={sendRecipient}
            onChange={(e) => setSendRecipient(e.target.value)}
          />
        </div>

        <div style={{ marginBottom: '12px' }}>
          <div
            style={{
              display: 'flex',
              justifyContent: 'space-between',
              marginBottom: '4px',
              fontSize: '11px',
            }}
          >
            <span style={{ color: 'var(--text-muted)' }}>AMOUNT</span>
            <span
              style={{ color: 'var(--accent-cyan)', cursor: 'pointer' }}
              onClick={() =>
                setSendAmount(
                  maxAvailable > 0
                    ? isSendingSol
                      ? maxAvailable.toFixed(4)
                      : maxAvailable.toString()
                    : '0',
                )
              }
            >
              Max:{' '}
              {isSendingSol
                ? `${formatSolAmount(maxAvailable)} SOL`
                : `${formatExactTokenAmount(maxAvailable, heldToken?.decimals)} ${heldToken?.symbol || ''}`}
            </span>
          </div>
          <input
            type="number"
            className="input-field"
            placeholder="0.0"
            value={sendAmount}
            onChange={(e) => setSendAmount(e.target.value)}
            min="0"
            step="any"
          />
        </div>

        <div
          style={{
            padding: '6px 10px',
            borderRadius: 'var(--radius-sm)',
            background: isDemoMode ? 'rgba(168, 85, 247, 0.1)' : 'rgba(255, 77, 77, 0.1)',
            border: `1px solid ${isDemoMode ? 'rgba(168, 85, 247, 0.25)' : 'rgba(255, 77, 77, 0.25)'}`,
            color: isDemoMode ? '#c084fc' : '#ff6b6b',
            fontSize: '11px',
            fontWeight: 600,
            marginBottom: '12px',
          }}
        >
          {isDemoMode
            ? '🧪 DEMO MODE: Paper transfer simulation only. No real keys or Solana broadcast.'
            : '🔒 LIVE MODE: Transfers are disabled in Phase 1 and will fail closed safely.'}
        </div>

        {!isDemoMode && (
          <div style={{ marginBottom: '16px' }}>
            <label
              style={{
                display: 'block',
                fontSize: '11px',
                color: 'var(--text-muted)',
                marginBottom: '4px',
              }}
            >
              ENTER KEYSTORE PASSWORD TO SIGN
            </label>
            <input
              type="password"
              className="input-field"
              placeholder="Local encryption password"
              value={sendPassword}
              onChange={(e) => setSendPassword(e.target.value)}
              onKeyDown={(e) => e.key === 'Enter' && onConfirmSend()}
            />
            {sendError && (
              <div
                style={{
                  color: 'var(--accent-red)',
                  fontSize: '11px',
                  marginTop: '6px',
                  fontWeight: 600,
                }}
              >
                ❌ {sendError}
              </div>
            )}
          </div>
        )}

        {sendError && isDemoMode && (
          <div
            style={{
              color: 'var(--accent-red)',
              fontSize: '11px',
              marginBottom: '12px',
              fontWeight: 600,
            }}
          >
            ❌ {sendError}
          </div>
        )}

        <div className="modal-actions">
          <button className="modal-btn-cancel" onClick={onClose} disabled={isSending}>
            CANCEL
          </button>
          <button
            className="modal-btn-confirm"
            onClick={onConfirmSend}
            disabled={isSending}
            style={{
              background: isDemoMode
                ? 'linear-gradient(135deg, #a855f7, #6366f1)'
                : undefined,
            }}
          >
            {isSending
              ? 'PROCESSING...'
              : isDemoMode
                ? '🧪 SIMULATE DEMO SEND'
                : '🔴 CONFIRM & SEND (FAILS CLOSED)'}
          </button>
        </div>
      </div>
    </div>
  );
}
