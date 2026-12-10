export const PUBLIC_SOLANA_RPC = 'https://api.mainnet-beta.solana.com';
// Tauri IPC invoke wrapper with web fallback
export async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const isTauri = typeof window !== 'undefined' && Boolean((window as any).__TAURI_INTERNALS__ || (window as any).__TAURI__);
  if (isTauri) {
    const { invoke } = await import('@tauri-apps/api/core');
    // Execute command directly via Tauri without catching and masking errors!
    return await invoke<T>(cmd, args);
  }

  // Browser fallback: Refuse wallet creation/import outside native app; never offer simulated wallets in live path
  if (cmd === 'list_local_wallets') {
    return [] as T;
  }
  if (cmd === 'create_new_wallet') {
    throw new Error('Wallet creation is refused outside the native desktop app. Encrypted keystores require the native runtime.');
  }
  if (cmd === 'import_wallet_private_key') {
    throw new Error('Wallet import is refused outside the native desktop app. Encrypted keystores require the native runtime.');
  }
  if (cmd === 'get_wallet_balance') {
    const pubkey = args?.pubkey as string;
    const rpcUrl = (args?.rpc_url as string) || (args?.rpcUrl as string) || PUBLIC_SOLANA_RPC;
    try {
      const res = await fetch(rpcUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'getBalance',
          params: [pubkey, { commitment: 'confirmed' }],
        }),
      });
      const data = await res.json();
      const lamports = data?.result?.value || 0;
      return (lamports / 1_000_000_000) as T;
    } catch {
      return 0.0 as T;
    }
  }
  if (cmd === 'get_token_balance') {
    const pubkey = args?.pubkey as string;
    const mint = args?.mint as string;
    const rpcUrl = (args?.rpc_url as string) || (args?.rpcUrl as string) || PUBLIC_SOLANA_RPC;
    try {
      const res = await fetch(rpcUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'getTokenAccountsByOwner',
          params: [pubkey, { mint }, { encoding: 'jsonParsed', commitment: 'confirmed' }],
        }),
      });
      const data = await res.json();
      const accounts = data?.result?.value || [];
      let totalAtomic = 0;
      let decimals = 0;
      let totalUi = 0;
      for (const acc of accounts) {
        const info = acc?.account?.data?.parsed?.info?.tokenAmount;
        const atomic = parseInt(info?.amount || '0');
        totalAtomic += atomic;
        decimals = info?.decimals || 0;
        const uiAmt = info?.uiAmount !== undefined && info?.uiAmount !== null
          ? info.uiAmount
          : (decimals > 0 ? atomic / Math.pow(10, decimals) : atomic);
        totalUi += uiAmt;
      }
      return {
        mint,
        amount_atomic: totalAtomic,
        decimals,
        ui_amount: totalUi,
        ui_amount_string: totalUi.toString(),
      } as T;
    } catch {
      return { mint, amount_atomic: 0, decimals: 0, ui_amount: 0, ui_amount_string: '0' } as T;
    }
  }
  if (cmd === 'get_wallet_token_accounts') {
    const pubkey = args?.pubkey as string;
    const rpcUrl = (args?.rpc_url as string) || (args?.rpcUrl as string) || PUBLIC_SOLANA_RPC;
    try {
      const res = await fetch(rpcUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'getTokenAccountsByOwner',
          params: [pubkey, { programId: 'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA' }, { encoding: 'jsonParsed', commitment: 'confirmed' }],
        }),
      });
      const data = await res.json();
      const accounts = data?.result?.value || [];
      const list = [];
      for (const acc of accounts) {
        const info = acc?.account?.data?.parsed?.info;
        const mint = info?.mint;
        const tAmt = info?.tokenAmount;
        const atomic = parseInt(tAmt?.amount || '0');
        const dec = tAmt?.decimals || 0;
        const uiAmt = tAmt?.uiAmount !== undefined && tAmt?.uiAmount !== null
          ? tAmt.uiAmount
          : (dec > 0 ? atomic / Math.pow(10, dec) : atomic);
        if (atomic > 0 && mint) {
          list.push({
            mint,
            amount_atomic: atomic,
            decimals: dec,
            ui_amount: uiAmt,
            ui_amount_string: uiAmt.toString(),
          });
        }
      }
      return list as T;
    } catch {
      return [] as T;
    }
  }
  if (cmd === 'check_server_health') {
    try {
      const res = await fetch('http://localhost:8080/health');
      return res.ok as T;
    } catch {
      return false as T;
    }
  }
  if (cmd === 'compare_routes_command') {
    const params = (args as any)?.params;
    const serverUrl = (args as any)?.serverUrl || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/routes/compare`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(params),
      });
      if (res.ok) {
        return (await res.json()) as T;
      }
      const errText = await res.text();
      throw new Error(`Route comparator error (${res.status}): ${errText}`);
    } catch (e: any) {
      throw new Error(`Strategy server route comparison unreachable at ${serverUrl}: ${e.message}`);
    }
  }
  if (cmd === 'prepare_and_validate_swap_command') {
    // Fail closed in browser mode: Unsigned swap preparation and native Rust validation require the desktop environment.
    throw new Error('Swap transaction preparation and native validation is refused outside the desktop app. The native Rust validator and Solana RPC simulation require the desktop runtime.');
  }
  if (cmd === 'sign_and_submit_swap_candidate_command') {
    throw new Error('Live swap transaction signing and submission is refused outside the native desktop app. Encrypted keystores and native signing require the Tauri desktop runtime.');
  }
  if (cmd === 'query_swap_status_command') {
    throw new Error('Transaction confirmation status tracking requires the native desktop environment.');
  }
  if (cmd === 'create_limit_order_command') {
    const req = (args as any)?.req;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/create`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(req),
      });
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to create limit order');
      return json.data as T;
    } catch (e: any) {
      throw new Error(`Limit order creation failed: ${e.message}`);
    }
  }
  if (cmd === 'list_limit_orders_command') {
    const userPubkey = (args as any)?.user_pubkey;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/list?user_pubkey=${userPubkey}`);
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to list limit orders');
      return (json.data || []) as T;
    } catch (e: any) {
      throw new Error(`Limit order listing failed: ${e.message}`);
    }
  }
  if (cmd === 'cancel_limit_order_command') {
    const orderId = (args as any)?.order_id;
    const userPubkey = (args as any)?.user_pubkey;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/cancel`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ order_id: orderId, user_pubkey: userPubkey }),
      });
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to cancel limit order');
      return json.data as T;
    } catch (e: any) {
      throw new Error(`Limit order cancellation failed: ${e.message}`);
    }
  }
  if (cmd === 'send_limit_order_heartbeat_command') {
    const userPubkey = (args as any)?.user_pubkey;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/heartbeat`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ user_pubkey: userPubkey }),
      });
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Heartbeat failed');
      return json.data as T;
    } catch (e: any) {
      throw new Error(`Heartbeat failed: ${e.message}`);
    }
  }
  if (cmd === 'poll_pending_limit_signatures_command') {
    const userPubkey = (args as any)?.user_pubkey;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/pending-signatures?user_pubkey=${userPubkey}`);
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to fetch pending signatures');
      return (json.data || []) as T;
    } catch (e: any) {
      throw new Error(`Pending signatures fetch failed: ${e.message}`);
    }
  }
  if (cmd === 'revoke_mode2_authority_command') {
    const identifier = (args as any)?.identifier;
    const reason = (args as any)?.reason;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/mode2/revoke`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ identifier, reason }),
      });
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Revocation failed');
      return json.data as T;
    } catch (e: any) {
      throw new Error(`Revocation failed: ${e.message}`);
    }
  }
  if (cmd === 'get_mode2_audit_log_command') {
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/mode2/audit-log`);
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to fetch audit log');
      return (json.data || []) as T;
    } catch (e: any) {
      throw new Error(`Audit log fetch failed: ${e.message}`);
    }
  }
  if (cmd === 'provision_mode2_dedicated_wallet_command') {
    const ownerPubkey = (args as any)?.owner_pubkey;
    const serverUrl = (args as any)?.server_url || 'http://localhost:8080';
    try {
      const res = await fetch(`${serverUrl.replace(/\/$/, '')}/api/v1/limit-orders/mode2/provision-wallet`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          payload: {
            purpose: "Mode 2 Dedicated Trading Sub-Wallet",
            policy_version: 1,
            client_acknowledgement: "I consent to the server holding the isolated key for this sub-wallet."
          },
          user_pubkey: ownerPubkey,
          nonce: Date.now().toString(),
          timestamp_ms: Date.now(),
          network: "mainnet-beta",
          endpoint: "/api/v1/limit-orders/mode2/provision-wallet",
          action: "provision_wallet",
          signature_base58: "simulated_browser_signature"
        }),
      });
      const json = await res.json();
      if (!json.success) throw new Error(json.error || 'Failed to provision dedicated wallet');
      return json.data as T;
    } catch (e: any) {
      throw new Error(`Provisioning failed: ${e.message}`);
    }
  }
  if (cmd === 'sign_and_submit_limit_order_locally_command') {
    throw new Error('Local signing is refused outside the native desktop app. Keystores and local signing require Tauri desktop runtime.');
  }
  throw new Error(`Command ${cmd} not implemented in fallback`);
}

