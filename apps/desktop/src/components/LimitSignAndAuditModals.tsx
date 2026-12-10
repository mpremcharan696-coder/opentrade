import type {
  LimitOrder,
  LimitOrderAuditEntry,
  OrderSignatureRequest,
  WalletSummary,
} from '../types/trading';

export interface LocalSignModalProps {
  show: boolean;
  selectedSignatureRequest: OrderSignatureRequest | null;
  activeWallet: WalletSummary | null;
  limitOrders: LimitOrder[];
  localSignPassword: string;
  setLocalSignPassword: (pwd: string) => void;
  localSignError: string | null;
  isSigningLocally: boolean;
  onClose: () => void;
  onConfirm: () => void;
}

export function LocalSignModal({
  show,
  selectedSignatureRequest,
  activeWallet,
  limitOrders,
  localSignPassword,
  setLocalSignPassword,
  localSignError,
  isSigningLocally,
  onClose,
  onConfirm,
}: LocalSignModalProps) {
  if (!show || !selectedSignatureRequest || !activeWallet) return null;

  const matchingOrder = limitOrders.find((o) => o.order_id === selectedSignatureRequest.order_id);

  return (
    <div className="modal-backdrop">
      <div className="modal-content" style={{ width: '440px' }}>
        <div className="modal-header">
          <span className="modal-title">Review &amp; Sign Locally</span>
          <span
            className="modal-badge"
            style={{ background: 'rgba(168, 85, 247, 0.2)', color: '#c084fc' }}
          >
            MODE 1 DESKTOP
          </span>
        </div>

        <div
          style={{
            background: 'var(--bg-secondary)',
            padding: '12px',
            borderRadius: 'var(--radius-md)',
            marginBottom: '14px',
            fontSize: '11px',
          }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '6px' }}>
            <span style={{ color: 'var(--text-muted)' }}>Order ID:</span>
            <span style={{ fontWeight: 700 }}>#{selectedSignatureRequest.order_id}</span>
          </div>
          <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '6px' }}>
            <span style={{ color: 'var(--text-muted)' }}>Trigger Condition:</span>
            <span style={{ color: 'var(--accent-green)', fontWeight: 600 }}>
              {selectedSignatureRequest.trigger_reason}
            </span>
          </div>
          <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '6px' }}>
            <span style={{ color: 'var(--text-muted)' }}>Candidate Slot:</span>
            <span style={{ fontFamily: 'var(--font-mono)' }}>
              {selectedSignatureRequest.quote_freshness_slot}
            </span>
          </div>
          {matchingOrder && (
            <div style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span style={{ color: 'var(--text-muted)' }}>Signer Wallet:</span>
              <span style={{ fontFamily: 'var(--font-mono)' }}>
                {activeWallet.pubkey.slice(0, 6)}…{activeWallet.pubkey.slice(-6)}
              </span>
            </div>
          )}
        </div>

        <div style={{ marginBottom: '14px' }}>
          <label
            style={{
              fontSize: '11px',
              color: 'var(--text-muted)',
              display: 'block',
              marginBottom: '6px',
            }}
          >
            Enter Keystore Password to Unlock &amp; Sign
          </label>
          <input
            type="password"
            className="trade-input"
            value={localSignPassword}
            onChange={(e) => setLocalSignPassword(e.target.value)}
            placeholder="Your local keystore password"
            style={{ width: '100%' }}
            autoFocus
          />
        </div>

        <div
          style={{
            fontSize: '10px',
            color: 'var(--text-dim)',
            marginBottom: '14px',
            lineHeight: 1.4,
          }}
        >
          🔒 Native Rust validation ensures program allowlist, strict input caps, and minimum output
          floors before signing.
        </div>

        {localSignError && (
          <div style={{ color: 'var(--accent-red)', fontSize: '11px', marginBottom: '12px' }}>
            ⚠️ {localSignError}
          </div>
        )}

        <div className="modal-actions">
          <button className="modal-btn-cancel" onClick={onClose} disabled={isSigningLocally}>
            CANCEL
          </button>
          <button
            className="modal-btn-confirm"
            onClick={onConfirm}
            disabled={isSigningLocally}
            style={{ background: 'linear-gradient(135deg, #a855f7 0%, #7c3aed 100%)' }}
          >
            {isSigningLocally ? 'VALIDATING & SIGNING...' : 'SIGN & EXECUTE'}
          </button>
        </div>
      </div>
    </div>
  );
}

export interface Mode2AuditModalProps {
  show: boolean;
  logs: LimitOrderAuditEntry[];
  onClose: () => void;
}

export function Mode2AuditModal({ show, logs, onClose }: Mode2AuditModalProps) {
  if (!show) return null;

  return (
    <div className="modal-backdrop">
      <div className="modal-content" style={{ width: '560px', maxHeight: '80vh', overflowY: 'auto' }}>
        <div className="modal-header">
          <span className="modal-title">Mode 2 Key Access Audit Log</span>
          <span
            className="modal-badge"
            style={{ background: 'rgba(16, 185, 129, 0.15)', color: '#10b981' }}
          >
            IMMUTABLE TRAIL
          </span>
        </div>

        {logs.length === 0 ? (
          <div
            style={{
              textAlign: 'center',
              padding: '24px',
              color: 'var(--text-dim)',
              fontSize: '12px',
            }}
          >
            No server-side signing or revocation events logged yet.
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: '8px', marginBottom: '16px' }}>
            {logs.map((entry, idx) => (
              <div
                key={idx}
                style={{
                  background: 'var(--bg-secondary)',
                  padding: '10px',
                  borderRadius: 'var(--radius-sm)',
                  fontSize: '11px',
                  borderLeft: `3px solid ${entry.action.includes('revoked') || entry.action.includes('limit') ? 'var(--accent-red)' : 'var(--accent-green)'}`,
                }}
              >
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    marginBottom: '4px',
                  }}
                >
                  <span style={{ fontWeight: 700, textTransform: 'uppercase' }}>{entry.action}</span>
                  <span style={{ color: 'var(--text-dim)', fontFamily: 'var(--font-mono)' }}>
                    {new Date(entry.timestamp_ms).toLocaleTimeString()}
                  </span>
                </div>
                <div style={{ color: 'var(--text-muted)' }}>
                  Order #{entry.order_id} • {entry.reason}
                </div>
              </div>
            ))}
          </div>
        )}

        <div className="modal-actions">
          <button className="modal-btn-confirm" onClick={onClose}>
            CLOSE
          </button>
        </div>
      </div>
    </div>
  );
}
