import { formatExactTokenAmount, formatSolAmount, formatTokenAmount, type CompletedOrder } from '../types/trading';

export interface HistoryScreenProps {
  orderHistory: CompletedOrder[];
  isDemoMode: boolean;
}

export function HistoryScreen({ orderHistory, isDemoMode }: HistoryScreenProps) {
  return (
    <div>
      <div className="activity-header">
        <h2 className="activity-title">Activity</h2>
        <span className="activity-count">
          {orderHistory.length} {isDemoMode ? 'simulation' : 'transaction'}
          {orderHistory.length !== 1 ? 's' : ''}
        </span>
      </div>

      {orderHistory.length === 0 ? (
        <div className="empty-state-card">
          <svg
            width="36"
            height="36"
            viewBox="0 0 24 24"
            fill="none"
            stroke="var(--text-dim)"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
            style={{ marginBottom: '10px' }}
          >
            <circle cx="12" cy="12" r="10" />
            <polyline points="12 6 12 12 16 14" />
          </svg>
          <div className="empty-state-title">
            {isDemoMode ? 'No demo trades yet' : 'No transactions yet'}
          </div>
          <div className="empty-state-desc">
            {isDemoMode
              ? 'Paper trade simulations will appear here.'
              : 'Live transactions will appear here with execution metrics.'}
          </div>
        </div>
      ) : (
        <div className="activity-list">
          {orderHistory.map((item) => {
            const isBuy = item.type === 'buy';
            return (
              <div key={item.id} className="activity-item">
                <div className="activity-item-row">
                  <div className="activity-item-left">
                    <div className={`activity-icon ${isBuy ? 'buy' : 'sell'}`}>
                      <svg
                        width="16"
                        height="16"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="2.5"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      >
                        {isBuy ? (
                          <>
                            <line x1="12" y1="5" x2="12" y2="19" />
                            <polyline points="19 12 12 19 5 12" />
                          </>
                        ) : (
                          <>
                            <line x1="12" y1="19" x2="12" y2="5" />
                            <polyline points="5 12 12 5 19 12" />
                          </>
                        )}
                      </svg>
                    </div>
                    <div className="activity-item-info">
                      <div className="activity-item-action">
                        <span className={`activity-type ${isBuy ? 'buy' : 'sell'}`}>
                          {item.type.toUpperCase()}
                        </span>
                        <span className="activity-symbol">{item.symbol}</span>
                      </div>
                      <div className="activity-item-meta">
                        <span>{item.time}</span>
                        {item.executionMs !== undefined && (
                          <span className="activity-speed">
                            ⚡{' '}
                            {item.executionMs < 1000
                              ? `${item.executionMs}ms`
                              : `${(item.executionMs / 1000).toFixed(2)}s`}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>
                  <div className="activity-item-right">
                    <div
                      className={`activity-amount ${isBuy ? 'buy' : 'sell'}`}
                      title={`Exact: ${formatExactTokenAmount(item.amountTokens, item.decimals)} ${item.symbol}`}
                    >
                      {isBuy ? '+' : '-'}
                      {formatTokenAmount(item.amountTokens, item.decimals)} {item.symbol}
                    </div>
                    <div className="activity-sol" title={`Exact: ${item.amountSol} SOL`}>
                      {formatSolAmount(item.amountSol)} SOL
                    </div>
                  </div>
                </div>

                <div className="activity-item-footer">
                  <span className="activity-sig">
                    {item.signature.startsWith('SIMULATED_')
                      ? `${item.signature.slice(0, 18)}…`
                      : `${item.signature.slice(0, 8)}…${item.signature.slice(-6)}`}
                  </span>
                  {item.signature.startsWith('SIMULATED_') ? (
                    <span className="activity-sim-badge">SIMULATED</span>
                  ) : (
                    <a
                      href={`https://solscan.io/tx/${item.signature}`}
                      target="_blank"
                      rel="noreferrer"
                      className="activity-explorer-link"
                    >
                      View on Solscan ↗
                    </a>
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
