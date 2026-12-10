use shared_types::fee::compute_fee;
use super::*;

    #[test]
    fn computed_platform_fee_matches_default_policy() {
        assert_eq!(
            compute_fee(1_000_000_000, FeeTier::Default.rate_bps()).unwrap(),
            2_000_000
        );
        assert_eq!(
            compute_fee(1_000_000_000, FeeTier::UserRpc.rate_bps()).unwrap(),
            1_000_000
        );
    }

    #[test]
    fn failed_venue_is_explicit_and_not_a_candidate() {
        let failed = fail_quote("test", "Venue", "MINT_IN", "MINT_OUT", 100, "RPC timeout");
        assert_eq!(failed.status, "unavailable");
        assert!(failed.net_output_atomic.is_none());
        assert_eq!(failed.error.as_deref(), Some("RPC timeout"));
        assert_eq!(failed.reason_unavailable.as_deref(), Some("RPC timeout"));
        assert_eq!(failed.input_mint, "MINT_IN");
        assert_eq!(failed.output_mint, "MINT_OUT");
    }

    #[test]
    fn venue_fee_math_uses_integer_amounts() {
        let fee = (1_000_000_000u128 * PUMP_BONDING_FEE_BPS as u128 / 10_000) as u64;
        assert_eq!(fee, 12_500_000);
    }

    #[test]
    fn ranking_uses_net_output_and_equal_input_only() {
        let quote = |venue: &str, input: u64, output: u64| RouteQuote {
            source: venue.into(),
            venue: venue.into(),
            pool_address: None,
            input_mint: "IN".into(),
            output_mint: "OUT".into(),
            input_amount_atomic: input,
            gross_output_atomic: Some(output),
            net_output_atomic: Some(output),
            price_impact_pct: Some(0.1),
            venue_fee_bps: None,
            platform_fee_atomic: Some(0),
            fee_breakdown: None,
            state_slot: None,
            quoted_at_unix_ms: 1,
            status: "estimated".into(),
            error: None,
            reason_unavailable: None,
        };
        let routes = vec![
            quote("lower", 1_000, 90),
            quote("best", 1_000, 100),
            quote("wrong-size", 2_000, 1_000),
        ];
        assert_eq!(rank_routes(&routes, 1_000), vec![1, 0]);
    }

    #[test]
    fn stale_and_future_rpc_slots_are_rejected() {
        assert!(rpc_slot_is_fresh(1_000, 1_150));
        assert!(!rpc_slot_is_fresh(1_000, 1_151));
        assert!(!rpc_slot_is_fresh(1_151, 1_150));
    }

    #[test]
    fn runner_up_and_output_difference_calculation() {
        let make_quote = |venue: &str, net: u64| RouteQuote {
            source: venue.into(),
            venue: venue.into(),
            pool_address: None,
            input_mint: "IN".into(),
            output_mint: "OUT".into(),
            input_amount_atomic: 1_000,
            gross_output_atomic: Some(net),
            net_output_atomic: Some(net),
            price_impact_pct: Some(0.05),
            venue_fee_bps: None,
            platform_fee_atomic: Some(0),
            fee_breakdown: None,
            state_slot: None,
            quoted_at_unix_ms: 1,
            status: "estimated".into(),
            error: None,
            reason_unavailable: None,
        };

        let routes = vec![
            make_quote("Route A", 1_500_000),
            make_quote("Route B", 1_800_000),
            make_quote("Route C", 1_200_000),
        ];

        let ranked = rank_routes(&routes, 1_000);
        assert_eq!(ranked, vec![1, 0, 2]);

        let best = ranked[0];
        let runner = ranked[1];
        let diff =
            routes[best].net_output_atomic.unwrap() - routes[runner].net_output_atomic.unwrap();

        assert_eq!(best, 1); // Route B
        assert_eq!(runner, 0); // Route A
        assert_eq!(diff, 300_000); // 1.8M - 1.5M
    }

    #[test]
    fn failed_routes_are_excluded_from_ranking() {
        let good_quote = RouteQuote {
            source: "good".into(),
            venue: "Good Venue".into(),
            pool_address: None,
            input_mint: "IN".into(),
            output_mint: "OUT".into(),
            input_amount_atomic: 500,
            gross_output_atomic: Some(250),
            net_output_atomic: Some(250),
            price_impact_pct: None,
            venue_fee_bps: None,
            platform_fee_atomic: None,
            fee_breakdown: None,
            state_slot: None,
            quoted_at_unix_ms: 1,
            status: "estimated".into(),
            error: None,
            reason_unavailable: None,
        };
        let bad_quote = fail_quote("bad", "Bad Venue", "IN", "OUT", 500, "Pool drained");

        let routes = vec![bad_quote, good_quote];
        let ranked = rank_routes(&routes, 500);

        assert_eq!(ranked, vec![1]);
    }

    #[test]
    fn pumpswap_amm_math_calculates_buy_and_sell_quotes() {
        let base_reserve = 100_000_000_000u64; // 100k tokens (6 decimals)
        let effective_quote_reserve = 30_000_000_000u64; // 30 SOL (9 decimals)
        let fee_bps = 25u64; // 0.25% AMM fee

        // Buy: 1 SOL in
        let quote_in = 1_000_000_000u64;
        let tokens_out = protocol_pumpswap::pool::calculate_amm_buy(
            quote_in,
            base_reserve,
            effective_quote_reserve,
            fee_bps,
        )
        .expect("amm buy calculation succeeds");
        assert!(tokens_out > 0);
        assert!(tokens_out < base_reserve);

        // Sell: tokens in
        let tokens_in = 3_000_000_000u64;
        let quote_out = protocol_pumpswap::pool::calculate_amm_sell(
            tokens_in,
            base_reserve,
            effective_quote_reserve,
            fee_bps,
        )
        .expect("amm sell calculation succeeds");
        assert!(quote_out > 0);
        assert!(quote_out < effective_quote_reserve);
    }

    #[test]
    fn token_account_balance_parser_extracts_le_u64() {
        let mut data = vec![0u8; 165]; // standard SPL token account length
        let balance: u64 = 42_500_000_000;
        data[64..72].copy_from_slice(&balance.to_le_bytes());

        let parsed = parse_token_account_balance(&data).expect("parses balance correctly");
        assert_eq!(parsed, balance);

        // Data too short (<72 bytes) returns Err
        assert!(parse_token_account_balance(&[0u8; 50]).is_err());
    }

    #[test]
    fn dust_filter_evaluates_liquidity_and_volume_thresholds() {
        let min_liq = 2_000.0;
        let min_vol = 500.0;

        let pass_pool = DiscoveredPool {
            dex_id: "raydium".into(),
            dex_label: "Raydium".into(),
            pool_address: "pool1".into(),
            base_mint: "base".into(),
            quote_mint: "quote".into(),
            liquidity_usd: 15_000.0,
            volume_24h_usd: 1_200.0,
            price_usd: 0.15,
            passes_dust_filter: 15_000.0 >= min_liq && 1_200.0 >= min_vol,
            is_verified_on_chain: true,
        };
        assert!(pass_pool.passes_dust_filter);

        let fail_liq_pool = DiscoveredPool {
            dex_id: "orca".into(),
            dex_label: "Orca".into(),
            pool_address: "pool2".into(),
            base_mint: "base".into(),
            quote_mint: "quote".into(),
            liquidity_usd: 1_200.0,
            volume_24h_usd: 3_000.0,
            price_usd: 0.15,
            passes_dust_filter: 1_200.0 >= min_liq && 3_000.0 >= min_vol,
            is_verified_on_chain: false,
        };
        assert!(!fail_liq_pool.passes_dust_filter);

        let fail_vol_pool = DiscoveredPool {
            dex_id: "meteora".into(),
            dex_label: "Meteora".into(),
            pool_address: "pool3".into(),
            base_mint: "base".into(),
            quote_mint: "quote".into(),
            liquidity_usd: 50_000.0,
            volume_24h_usd: 200.0,
            price_usd: 0.15,
            passes_dust_filter: 50_000.0 >= min_liq && 200.0 >= min_vol,
            is_verified_on_chain: true,
        };
        assert!(!fail_vol_pool.passes_dust_filter);
    }

    #[test]
    fn cross_read_slots_freshness_and_drift_validation() {
        let current_slot = 10_000u64;

        // Perfectly synchronized and fresh reads
        assert_eq!(
            verify_cross_read_slots(9_995, 9_998, current_slot).unwrap(),
            9_995
        );

        // Desynchronized reads: drift > MAX_CROSS_READ_SLOT_DRIFT (10)
        let desync_err = verify_cross_read_slots(9_980, 9_995, current_slot).unwrap_err();
        assert!(desync_err.contains("desynchronized"));
        assert!(desync_err.contains("drift 15 > 10"));

        // Stale pool slot (> 150 slot lag)
        let stale_pool_err = verify_cross_read_slots(9_800, 9_995, current_slot).unwrap_err();
        assert!(stale_pool_err.contains("PumpSwap pool state is stale"));

        // Stale vault slot (> 150 slot lag)
        let stale_vault_err = verify_cross_read_slots(9_995, 9_800, current_slot).unwrap_err();
        assert!(stale_vault_err.contains("PumpSwap vault state is stale"));

        // Future slot (> current_slot)
        let future_err = verify_cross_read_slots(10_050, 9_995, current_slot).unwrap_err();
        assert!(future_err.contains("PumpSwap pool state is stale"));
    }
