import { DEX_LABELS } from '../constants/tokens';
import {
  formatExactTokenAmount,
  formatSolAmount,
  formatTokenAmount,
  type TokenHolding,
  type TokenItem,
  type WalletSummary,
} from '../types/trading';

export interface HomeScreenProps {
  isDemoMode: boolean;
  activeWallet: WalletSummary | null;
  isRefreshingBalance: boolean;
  totalPortfolioUsd: number;
  walletBalance: number;
  liquidSolUsd: number;
  solChange24h: number;
  holdings: TokenHolding[];
  totalTokensUsd: number;
  solPriceUsd: number;
  tokens: TokenItem[];
  effectiveCustomRpcActive: boolean;
  homeTab: 'trending' | 'trades';
  setHomeTab: (tab: 'trending' | 'trades') => void;
  homeTrendingFilter: string;
  setHomeTrendingFilter: (f: string) => void;
  setShowWalletModal: (show: boolean) => void;
  handleAirdropTestSol: () => void;
  updateWalletBalance: (pubkey: string) => void;
  setShowReceiveModal: (show: boolean) => void;
  setTradeViewMode: (mode: 'list' | 'detail') => void;
  setCurrentNav: (nav: 'home' | 'trade' | 'orders' | 'history') => void;
  setSendAsset: (asset: string) => void;
  setShowSendModal: (show: boolean) => void;
  handleOpenCoinDetail: (token: TokenItem, tab?: 'buy' | 'sell') => void;
  handleTradeHolding: (holding: TokenHolding) => void;
  handleSendHolding: (holding: TokenHolding) => void;
}

export function HomeScreen({
  isDemoMode,
  activeWallet,
  isRefreshingBalance,
  totalPortfolioUsd,
  walletBalance,
  liquidSolUsd,
  solChange24h,
  holdings,
  totalTokensUsd,
  solPriceUsd,
  tokens,
  effectiveCustomRpcActive,
  homeTab,
  setHomeTab,
  homeTrendingFilter,
  setHomeTrendingFilter,
  setShowWalletModal,
  handleAirdropTestSol,
  updateWalletBalance,
  setShowReceiveModal,
  setTradeViewMode,
  setCurrentNav,
  setSendAsset,
  setShowSendModal,
  handleOpenCoinDetail,
  handleTradeHolding,
  handleSendHolding,
}: HomeScreenProps) {
  return (
    <div>
      {/* Balance Hero â€” Phantom-style centered balance */}
      <div className="balance-hero">
        <div className="balance-hero-label">
          {isDemoMode ? 'Demo Portfolio' : 'Total Balance'}
          {isDemoMode ? (
            <button
              className="faucet-btn"
              onClick={handleAirdropTestSol}
              title="Claim +2.0 Demo SOL paper balance"
            >
              + Faucet
            </button>
          ) : (
            <button
              className="refresh-btn"
              onClick={() => activeWallet && updateWalletBalance(activeWallet.pubkey)}
              disabled={isRefreshingBalance}
              title="Refresh on-chain balance"
            >
              {isRefreshingBalance ? 'â†»' : 'â†»'}
            </button>
          )}
        </div>
        <div className="balance-hero-amount">
          ${totalPortfolioUsd.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })}
        </div>
        <div className="balance-hero-sub">
          <span className="balance-sol">â—Ž {formatSolAmount(walletBalance)} SOL</span>
          <span className="balance-sol-usd">(${liquidSolUsd.toFixed(2)})</span>
          <span className={`balance-change ${solChange24h >= 0 ? 'positive' : 'negative'}`}>
            {solChange24h >= 0 ? 'â–² +' : 'â–¼ '}{solChange24h.toFixed(1)}%
          </span>
        </div>
        {holdings.length > 0 && (
          <div className="balance-hero-tokens">
            {holdings.length} token{holdings.length !== 1 ? 's' : ''} Â· ${totalTokensUsd.toFixed(2)}
          </div>
        )}
        <div className="balance-hero-rate">
          1 SOL = ${solPriceUsd.toFixed(2)}
        </div>
      </div>

      {/* Home Action Buttons (Deposit, Swap, Send, Receive) â€” MetaMask & Phantom Layout */}
      <div className="home-action-row">
        <button className="home-action-item" onClick={() => setShowReceiveModal(true)}>
          <div className="home-action-circle deposit-circle">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>
            </svg>
          </div>
          <span className="home-action-label">Deposit</span>
        </button>
        <button className="home-action-item" onClick={() => { setTradeViewMode('list'); setCurrentNav('trade'); }}>
          <div className="home-action-circle swap-circle">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <polyline points="17 1 21 5 17 9"/><path d="M3 11V9a4 4 0 0 1 4-4h14"/>
              <polyline points="7 23 3 19 7 15"/><path d="M21 13v2a4 4 0 0 1-4 4H3"/>
            </svg>
          </div>
          <span className="home-action-label">Swap</span>
        </button>
        <button className="home-action-item" onClick={() => { setSendAsset('SOL'); setShowSendModal(true); }}>
          <div className="home-action-circle">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <line x1="7" y1="17" x2="17" y2="7"/><polyline points="7 7 17 7 17 17"/>
            </svg>
          </div>
          <span className="home-action-label">Send</span>
        </button>
        <button className="home-action-item" onClick={() => setShowReceiveModal(true)}>
          <div className="home-action-circle">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <line x1="17" y1="7" x2="7" y2="17"/><polyline points="17 17 7 17 7 7"/>
            </svg>
          </div>
          <span className="home-action-label">Receive</span>
        </button>
      </div>

      {/* Wallet & Fee Summary Strip */}
      <div className="earn-promo-card">
        <div className="earn-promo-left">
          <div className="earn-promo-badge">
            {effectiveCustomRpcActive ? 'CUSTOM RPC Â· 10 BPS' : 'STANDARD RPC Â· 20 BPS'}
          </div>
          <div className="earn-promo-title">
            Spendable {formatSolAmount(walletBalance)} SOL Â· {holdings.length} Token{holdings.length !== 1 ? 's' : ''}
          </div>
          <div className="earn-promo-desc">
            {isDemoMode
              ? 'Paper trading mode active. Balances and signatures are simulated locally.'
              : 'Live Solana mainnet wallet. All swaps and orders pass local transaction validation before signing.'}
          </div>
        </div>
        <button
          className="earn-promo-btn"
          onClick={() => { setTradeViewMode('list'); setCurrentNav('trade'); }}
        >
          Swap â†—
        </button>
      </div>

      {/* Horizontal Menu: Trades | Trending */}
      <div className="home-nav-tabs">
        <button
          className={`home-nav-tab ${homeTab === 'trades' ? 'active' : ''}`}
          onClick={() => setHomeTab('trades')}
        >
          {isDemoMode ? `Positions (${holdings.length})` : `Assets (${holdings.length})`}
        </button>
        <button
          className={`home-nav-tab ${homeTab === 'trending' ? 'active' : ''}`}
          onClick={() => setHomeTab('trending')}
        >
          Trending
        </button>
      </div>

      {homeTab === 'trades' ? (
        <div>
          {/* Open Trades / Positions Section */}
          <div className="holdings-section">
            <div className="holdings-header">
              <span>{isDemoMode ? `Positions (${holdings.length})` : 'Assets'}</span>
              {isDemoMode && <span className="holdings-badge demo">PAPER</span>}
            </div>

            {holdings.length === 0 ? (
              !activeWallet ? (
                <div className="empty-state-card">
                  <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="var(--text-dim)" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" style={{marginBottom: '8px'}}>
                    <rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>
                  </svg>
                  <div className="empty-state-title">No Wallet Connected</div>
                  <div className="empty-state-desc">Create or import an encrypted keystore to view your Solana assets.</div>
                  <button className="empty-state-action" onClick={() => setShowWalletModal(true)}>
                    Connect / Create Wallet
                  </button>
                </div>
              ) : walletBalance === 0 ? (
                <div className="fund-wallet-card">
                  <div className="fund-wallet-graphic">
                    <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                      <rect x="2" y="5" width="20" height="14" rx="2" />
                      <line x1="2" y1="10" x2="22" y2="10" />
                    </svg>
                  </div>
                  <div className="fund-wallet-title">Fund your wallet</div>
                  <div className="fund-wallet-desc">
                    Get your wallet ready to trade on Solana. Deposit SOL to cover network gas and token swaps.
                  </div>
                  <button
                    className="fund-wallet-action"
                    onClick={() => setShowReceiveModal(true)}
                  >
                    Add funds
                  </button>
                </div>
              ) : (
                <div className="empty-state-card">
                  <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="var(--text-dim)" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" style={{marginBottom: '8px'}}>
                    <circle cx="12" cy="12" r="10"/><line x1="12" y1="8" x2="12" y2="12"/><line x1="12" y1="16" x2="12.01" y2="16"/>
                  </svg>
                  <div className="empty-state-title">{isDemoMode ? 'No positions yet' : 'No token holdings yet'}</div>
                  <div className="empty-state-desc">
                    {isDemoMode ? 'Open your first demo trade with 0.20% fees' : `You have ${formatSolAmount(walletBalance)} SOL available. Swap into trending Solana tokens.`}
                  </div>
                  <button
                    className="empty-state-action"
                    onClick={() => { setTradeViewMode('list'); setCurrentNav('trade'); }}
                  >
                    Start Trading
                  </button>
                </div>
              )
            ) : (
              <div className="holdings-cards-list">
                {holdings.map((h) => {
                  const live = tokens.find((t) => t.mint === h.mint);
                  const livePrice = live ? live.priceUsd : h.avgBuyPriceUsd;
                  const curVal = h.amount * livePrice;
                  const costVal = h.amount * h.avgBuyPriceUsd;
                  const pnlUsd = curVal - costVal;
                  const pnlPct = costVal > 0 ? (pnlUsd / costVal) * 100 : 0;
                  const isProfitable = pnlUsd >= 0;

                  return (
                    <div key={h.mint} className="holding-card">
                      <div className="holding-main-row" onClick={() => handleTradeHolding(h)}>
                        <div className="holding-token-info">
                          {h.imageUrl ? (
                            <img
                              src={h.imageUrl}
                              alt={h.symbol}
                              className="holding-token-avatar"
                              onError={(e) => { (e.target as HTMLImageElement).style.display = 'none'; }}
                            />
                          ) : (
                            <div className="holding-token-avatar-fallback">{h.symbol.charAt(0)}</div>
                          )}
                          <div className="holding-token-names">
                            <div style={{ display: 'flex', alignItems: 'center', gap: '6px' }}>
                              <span className="holding-token-symbol">{h.symbol}</span>
                              <span className="verified-badge" title="Verified Token Account">âœ“</span>
                              <span className={`pnl-badge ${isProfitable ? 'positive' : 'negative'}`}>
                                {isProfitable ? 'â–² +' : 'â–¼ -'}${Math.abs(pnlUsd).toFixed(2)} ({isProfitable ? '+' : ''}{pnlPct.toFixed(1)}%)
                              </span>
                            </div>
                            <span className="holding-token-subname">{h.name}</span>
                          </div>
                        </div>
                        <div className="holding-values">
                          <div className="holding-fiat-val">${curVal.toFixed(2)}</div>
                          <div
                            className="holding-token-amt"
                            title={`Exact: ${formatExactTokenAmount(h.amount, h.decimals)} ${h.symbol}${h.rawAmountAtomic ? ` (${h.rawAmountAtomic} atomic)` : ''}`}
                          >
                            {formatTokenAmount(h.amount, h.decimals)} {h.symbol}
                          </div>
                        </div>
                      </div>

                      <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: '10px', color: 'var(--text-dim)', borderTop: '1px solid rgba(255, 255, 255, 0.04)', paddingTop: '6px' }}>
                        <span>Avg Entry: ${h.avgBuyPriceUsd < 0.01 ? h.avgBuyPriceUsd.toFixed(6) : h.avgBuyPriceUsd.toFixed(4)}</span>
                        <span>Now: ${livePrice < 0.01 ? livePrice.toFixed(6) : livePrice.toFixed(4)}</span>
                      </div>

                      {/* Quick actions for this holding */}
                      <div className="holding-quick-actions">
                        <button className="holding-sub-btn trade-btn" onClick={() => handleTradeHolding(h)}>
                          â‡„ Trade / Sell
                        </button>
                        <button className="holding-sub-btn" onClick={() => handleSendHolding(h)}>
                          â†‘ Send
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      ) : (
        /* Trending Tab (Phantom Style) */
        <div>
          <div className="holdings-header">
            <span>Trending Tokens</span>
            <span className="holdings-badge">TAP TO TRADE</span>
          </div>

          <div className="wallet-search-pill">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="var(--text-dim)" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
              <circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/>
            </svg>
            <input
              type="text"
              className="wallet-search-input"
              placeholder="Search trending tokens..."
              value={homeTrendingFilter}
              onChange={(e) => setHomeTrendingFilter(e.target.value)}
            />
          </div>

          <div className="holdings-cards-list">
            {tokens
              .filter((t) => {
                const q = homeTrendingFilter.trim().toLowerCase();
                if (!q) return true;
                return t.symbol.toLowerCase().includes(q) || t.name.toLowerCase().includes(q) || t.mint.toLowerCase().includes(q);
              })
              .slice(0, 10)
              .map((tok, idx) => (
                <div
                  key={tok.mint}
                  className="holding-card"
                  style={{ cursor: 'pointer' }}
                  onClick={() => handleOpenCoinDetail(tok)}
                >
                  <div className="holding-main-row">
                    <div className="holding-token-info">
                      <div className={`rank-pill ${idx === 0 ? 'gold' : idx === 1 ? 'silver' : idx === 2 ? 'bronze' : ''}`}>
                        {idx + 1}
                      </div>
                      {tok.imageUrl ? (
                        <img
                          src={tok.imageUrl}
                          alt={tok.symbol}
                          className="holding-token-avatar"
                          onError={(e) => { (e.target as HTMLImageElement).style.display = 'none'; }}
                        />
                      ) : (
                        <div className="holding-token-avatar-fallback">{tok.symbol.charAt(0)}</div>
                      )}
                      <div className="holding-token-names">
                        <div style={{ display: 'flex', alignItems: 'center', gap: '6px' }}>
                          <span className="holding-token-symbol">{tok.symbol}</span>
                          <span className="verified-badge" title="Verified Token">âœ“</span>
                          <span className={`dex-tag ${tok.dexId}`} style={{ fontSize: '9px', padding: '1px 5px' }}>
                            {DEX_LABELS[tok.dexId] || tok.dexId}
                          </span>
                        </div>
                        <span className="holding-token-subname">{tok.name}</span>
                      </div>
                    </div>
                    <div className="holding-values">
                      <div className="holding-fiat-val">${tok.priceUsd < 0.01 ? tok.priceUsd.toFixed(6) : tok.priceUsd.toFixed(4)}</div>
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'flex-end', gap: '6px', fontSize: '10px' }}>
                        <span style={{ color: tok.change24h >= 0 ? 'var(--accent-green)' : 'var(--accent-red)', fontWeight: 700 }}>
                          {tok.change24h >= 0 ? '+' : ''}{tok.change24h.toFixed(1)}%
                        </span>
                        <span style={{ color: 'var(--text-dim)' }}>
                          ${tok.volume24h >= 1_000_000 ? (tok.volume24h / 1_000_000).toFixed(1) + 'M' : (tok.volume24h / 1000).toFixed(0) + 'k'} Vol
                        </span>
                      </div>
                    </div>
                  </div>
                </div>
              ))}
          </div>
        </div>
      )}
    </div>
  );
}
