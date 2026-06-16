//! PreStocks MVP – Anchor v0.29 / v0.30
//!
//! Three tightly-coupled modules in one program:
//!   • Module 1 – Asset Wrapper & Vault  (SPL token wrapping)
//!   • Module 2 – PreStocksAMM           (oracle-guided virtual-curve AMM)
//!   • Module 3 – Oracle Calibration & Settlement
//!
//! Build:   anchor build
//! Test:    anchor test
//! Deploy:  anchor deploy --provider.cluster devnet

use anchor_lang::prelude::*;
use anchor_spl::{
    associated_token::AssociatedToken,
    token::{self, Burn, Mint, MintTo, Token, TokenAccount, Transfer},
};

declare_id!("PreStkMVP1111111111111111111111111111111111");

// ─────────────────────────────────────────────────────────────────────────────
// Program-wide constants
// ─────────────────────────────────────────────────────────────────────────────

/// Fixed-point scale for prices (6 decimals).  1_000_000 == $1.00.
pub const PRICE_SCALE: u64 = 1_000_000;

/// Basis-point denominator used for fees and deviation bounds.
pub const BPS: u128 = 10_000;

/// Default base swap fee: 0.30 % (30 bps).
pub const BASE_FEE_BPS: u128 = 30;

/// Hard per-trade ceiling: post-trade pool price may not deviate more than
/// 30 % (3 000 bps) from the oracle target.  Prevents one-shot pool drain.
pub const MAX_TRADE_DEV_BPS: u64 = 3_000;

// ─────────────────────────────────────────────────────────────────────────────
// Custom errors
// ─────────────────────────────────────────────────────────────────────────────

#[error_code]
pub enum PreStocksError {
    #[msg("Caller is not the authorised operator")]
    Unauthorized,
    #[msg("Market has already been settled – trading frozen")]
    MarketSettled,
    #[msg("Market has not been settled yet")]
    MarketNotSettled,
    #[msg("Output below caller's minimum (slippage guard)")]
    SlippageExceeded,
    #[msg("Insufficient liquidity in pool")]
    InsufficientLiquidity,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("Amount must be > 0")]
    ZeroAmount,
    #[msg("Trade would push price beyond MAX_TRADE_DEV_BPS from oracle")]
    ExceedsMaxDeviation,
    #[msg("Oracle update magnitude exceeds pool's max_price_deviation guard-rail")]
    PriceUpdateTooLarge,
    #[msg("Settlement outcome must be exactly 0 or PRICE_SCALE (1_000_000)")]
    InvalidOutcome,
    #[msg("Target price must be strictly between 0 and PRICE_SCALE")]
    InvalidTargetPrice,
    #[msg("LP token amount is zero")]
    ZeroLpAmount,
}

// ─────────────────────────────────────────────────────────────────────────────
// State accounts
// ─────────────────────────────────────────────────────────────────────────────

/// MODULE 1 – vault that escrows raw Polymarket outcome tokens and controls
/// the corresponding w_asset mint.
#[account]
pub struct VaultAccount {
    /// Authorised operator (only this key may deposit/mint).
    pub operator: Pubkey,        // 32
    /// Polymarket outcome-token mint accepted by this vault.
    pub underlying_mint: Pubkey, // 32
    /// Wrapped-asset mint; mint authority == VaultAccount PDA.
    pub w_asset_mint: Pubkey,    // 32
    /// Total underlying tokens currently held in the vault ATA.
    pub total_deposited: u64,    // 8
    /// PDA bump for VaultAccount itself.
    pub bump: u8,                // 1
    /// PDA bump for the w_asset_mint.
    pub w_asset_mint_bump: u8,   // 1
}
impl VaultAccount {
    /// Account size with 8-byte Anchor discriminator.
    pub const LEN: usize = 8 + 32 + 32 + 32 + 8 + 1 + 1;
}

/// MODULE 2+3 – AMM pool state: reserves, oracle price, settlement flag.
#[account]
pub struct AmmPool {
    /// Authorised operator (updates oracle, settles, manages MM liquidity).
    pub operator: Pubkey,           // 32
    /// w_asset mint traded against USDC in this pool.
    pub w_asset_mint: Pubkey,       // 32
    /// Stable-coin / quote-asset mint (expected: USDC, 6 dec).
    pub usdc_mint: Pubkey,          // 32
    /// Pool-owned token account holding w_asset reserves.
    pub w_asset_vault: Pubkey,      // 32
    /// Pool-owned token account holding USDC reserves.
    pub usdc_vault: Pubkey,         // 32
    /// LP token mint; mint/burn authority == AmmPool PDA.
    pub lp_mint: Pubkey,            // 32
    /// Off-chain oracle price of one w_asset in USDC (PRICE_SCALE units).
    /// e.g. 650_000 == $0.65 per w_asset.
    pub target_price: u64,          // 8
    /// Max price change allowed per oracle-update call (BPS).
    /// e.g. 1_000 == no single call may move target by > 10 %.
    pub max_price_deviation: u64,   // 8
    /// True after settle_market is called.
    pub settled: bool,              // 1
    /// Final resolution price; 0 or PRICE_SCALE.
    pub final_price: u64,           // 8
    /// Tracked LP supply (mirrors the LP mint's supply for clean math).
    pub lp_supply: u64,             // 8
    /// PDA bumps cached to avoid re-derivation in CPIs.
    pub bump: u8,                   // 1
    pub lp_mint_bump: u8,           // 1
    pub w_asset_vault_bump: u8,     // 1
    pub usdc_vault_bump: u8,        // 1
}
impl AmmPool {
    pub const LEN: usize = 8
        + 32 * 6  // 6 Pubkeys
        + 8 + 8   // target_price, max_price_deviation
        + 1       // settled
        + 8 + 8   // final_price, lp_supply
        + 1 + 1 + 1 + 1; // 4 bumps
}

// ─────────────────────────────────────────────────────────────────────────────
// Math helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Integer square root (Newton's method, no FP).
fn isqrt(n: u128) -> u128 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) >> 1;
    while y < x {
        x = y;
        y = (x + n / x) >> 1;
    }
    x
}

/// Oracle-guided virtual-curve swap output.
///
/// # How it works (see full technical note at the bottom of this file)
///
/// 1. Compute *virtual* reserves (x_v, y_v) that are:
///    (a) centred on `target_price`  (y_v / x_v == target_price / PRICE_SCALE), and
///    (b) have the same total USD value as the real reserves valued at oracle price.
///
/// 2. Run a standard constant-product swap on (x_v, y_v) → `raw_out`.
///    This ensures every quote reflects the oracle price, not the (possibly
///    stale/manipulated) pool price.
///
/// 3. Apply a direction-aware dynamic fee:
///    • Stabilising trade (pushes pool price → oracle): fee ≤ BASE_FEE, can reach 0.
///    • Destabilising trade                           : fee = BASE + deviation surcharge.
///
/// 4. Guard: if the post-trade real pool price would deviate > MAX_TRADE_DEV_BPS
///    from oracle, reject the trade.  This prevents single-tx pool drain even
///    when virtual pricing and fee skew aren't sufficient.
///
/// 5. Cap output at actual real reserves (solvency).
fn get_amount_out(
    reserve_w: u64,    // pool's real w_asset balance
    reserve_u: u64,    // pool's real USDC balance
    amount_in: u64,
    target_price: u64, // oracle price in PRICE_SCALE units
    selling_w: bool,   // true → w_asset in, USDC out | false → USDC in, w_asset out
) -> Result<u64> {
    require!(reserve_w > 0 && reserve_u > 0, PreStocksError::InsufficientLiquidity);
    require!(amount_in > 0, PreStocksError::ZeroAmount);

    let x  = reserve_w as u128;
    let y  = reserve_u as u128;
    let ai = amount_in as u128;
    let ps = PRICE_SCALE as u128;
    let tp = target_price as u128; // guaranteed > 0 by callers

    // ── 1. Real pool price (PRICE_SCALE units) ────────────────────────────
    // pool_price = y / x * PRICE_SCALE
    let pool_price = y
        .checked_mul(ps).ok_or(error!(PreStocksError::MathOverflow))?
        .checked_div(x).ok_or(error!(PreStocksError::MathOverflow))?;

    // ── 2. Virtual reserves at target price with same total value ─────────
    //
    // Total pool value in USDC at oracle price:
    //   V = x * tp / ps + y
    //
    // Virtual reserves satisfying (price == tp) and (x_v * y_v == real k):
    //   ... actually we don't preserve real k; we use an equal-value split:
    //   x_v = V * ps / (2 * tp)
    //   y_v = V / 2
    //
    // This gives y_v / x_v = tp / ps ✓  (virtual price == oracle price)
    //
    let v = x
        .checked_mul(tp).ok_or(error!(PreStocksError::MathOverflow))?
        .checked_div(ps).ok_or(error!(PreStocksError::MathOverflow))?
        .checked_add(y).ok_or(error!(PreStocksError::MathOverflow))?;

    let two_tp = 2u128.checked_mul(tp).ok_or(error!(PreStocksError::MathOverflow))?;
    let x_v = v
        .checked_mul(ps).ok_or(error!(PreStocksError::MathOverflow))?
        .checked_div(two_tp).ok_or(error!(PreStocksError::MathOverflow))?;
    let y_v = v.checked_div(2).ok_or(error!(PreStocksError::MathOverflow))?;
    let k_v = x_v.checked_mul(y_v).ok_or(error!(PreStocksError::MathOverflow))?;

    // ── 3. CPAMM on virtual reserves ──────────────────────────────────────
    let raw_out: u128 = if selling_w {
        // Δx into virtual pool → USDC out
        let xv_new = x_v.checked_add(ai).ok_or(error!(PreStocksError::MathOverflow))?;
        let yv_new = k_v.checked_div(xv_new).ok_or(error!(PreStocksError::MathOverflow))?;
        y_v.saturating_sub(yv_new)
    } else {
        // USDC into virtual pool → Δx out
        let yv_new = y_v.checked_add(ai).ok_or(error!(PreStocksError::MathOverflow))?;
        let xv_new = k_v.checked_div(yv_new).ok_or(error!(PreStocksError::MathOverflow))?;
        x_v.saturating_sub(xv_new)
    };

    // ── 4. Direction-aware dynamic fee ────────────────────────────────────
    // deviation = |pool_price - target| / target  in BPS, capped at 50 %.
    let dev_bps: u128 = if pool_price >= tp {
        pool_price.saturating_sub(tp)
            .saturating_mul(10_000)
            .checked_div(tp).unwrap_or(10_000)
    } else {
        tp.saturating_sub(pool_price)
            .saturating_mul(10_000)
            .checked_div(tp).unwrap_or(10_000)
    }.min(5_000);

    // Selling w_asset drives its price down; buying drives it up.
    let stabilising = if selling_w { pool_price > tp } else { pool_price < tp };

    let fee_bps: u128 = if stabilising {
        BASE_FEE_BPS.saturating_sub(dev_bps / 2) // min 0
    } else {
        (BASE_FEE_BPS + dev_bps).min(9_900)       // max 99 %
    };

    let amount_out = raw_out
        .saturating_mul(BPS - fee_bps)
        .checked_div(BPS)
        .ok_or(error!(PreStocksError::MathOverflow))?;

    // ── 5. Solvency cap ───────────────────────────────────────────────────
    let max_out = if selling_w { y } else { x };
    let amount_out = amount_out.min(max_out);
    require!(amount_out > 0, PreStocksError::InsufficientLiquidity);

    // ── 6. Post-trade price deviation guard ───────────────────────────────
    // Recompute real reserves after the trade; reject if price drift > limit.
    let (x_new, y_new) = if selling_w {
        (x.saturating_add(ai), y.saturating_sub(amount_out))
    } else {
        (x.saturating_sub(amount_out), y.saturating_add(ai))
    };
    if x_new > 0 && y_new > 0 {
        let new_price = y_new
            .saturating_mul(ps)
            .checked_div(x_new)
            .unwrap_or(0);
        let new_dev: u128 = if new_price >= tp {
            new_price.saturating_sub(tp).saturating_mul(10_000).checked_div(tp).unwrap_or(10_000)
        } else {
            tp.saturating_sub(new_price).saturating_mul(10_000).checked_div(tp).unwrap_or(10_000)
        };
        require!(
            new_dev <= MAX_TRADE_DEV_BPS as u128,
            PreStocksError::ExceedsMaxDeviation
        );
    }

    Ok(amount_out as u64)
}

// ─────────────────────────────────────────────────────────────────────────────
// Program entry-points
// ─────────────────────────────────────────────────────────────────────────────
#[program]
pub mod prestocks {
    use super::*;

    // ══════════════════════════════════════════════════════════════════════
    // MODULE 1 – ASSET WRAPPER & VAULT
    // ══════════════════════════════════════════════════════════════════════

    /// Initialise a vault for a specific Polymarket outcome-token mint.
    /// Creates the VaultAccount PDA, the w_asset SPL Mint PDA, and the
    /// ATA that will hold deposited underlying tokens.
    pub fn initialize_vault(ctx: Context<InitializeVault>) -> Result<()> {
        let vault = &mut ctx.accounts.vault;
        vault.operator         = ctx.accounts.operator.key();
        vault.underlying_mint  = ctx.accounts.underlying_mint.key();
        vault.w_asset_mint     = ctx.accounts.w_asset_mint.key();
        vault.total_deposited  = 0;
        vault.bump             = ctx.bumps.vault;
        vault.w_asset_mint_bump = ctx.bumps.w_asset_mint;

        msg!(
            "Vault initialised: underlying={} w_asset={}",
            vault.underlying_mint,
            vault.w_asset_mint
        );
        Ok(())
    }

    /// Deposit `amount` underlying (Polymarket) tokens into the vault ATA and
    /// mint 1:1 w_asset tokens to `operator_w_asset_account`.
    /// Only the operator may call this.
    pub fn deposit_and_mint(ctx: Context<DepositAndMint>, amount: u64) -> Result<()> {
        require!(amount > 0, PreStocksError::ZeroAmount);
        require!(
            ctx.accounts.operator.key() == ctx.accounts.vault.operator,
            PreStocksError::Unauthorized
        );

        let vault = &mut ctx.accounts.vault;
        let underlying_mint = vault.underlying_mint;
        let vault_bump      = vault.bump;
        let w_mint_bump     = vault.w_asset_mint_bump;

        // Transfer underlying → vault ATA
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.operator_underlying.to_account_info(),
                    to:        ctx.accounts.vault_underlying.to_account_info(),
                    authority: ctx.accounts.operator.to_account_info(),
                },
            ),
            amount,
        )?;

        // Mint 1:1 w_asset to operator
        let vault_seeds: &[&[u8]] = &[
            b"vault",
            underlying_mint.as_ref(),
            &[vault_bump],
        ];
        token::mint_to(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                MintTo {
                    mint:      ctx.accounts.w_asset_mint.to_account_info(),
                    to:        ctx.accounts.operator_w_asset.to_account_info(),
                    authority: ctx.accounts.vault.to_account_info(),
                },
                &[vault_seeds],
            ),
            amount,
        )?;

        vault.total_deposited = vault
            .total_deposited
            .checked_add(amount)
            .ok_or(error!(PreStocksError::MathOverflow))?;

        msg!("Deposited {} underlying; minted {} w_asset", amount, amount);
        Ok(())
    }

    // ══════════════════════════════════════════════════════════════════════
    // MODULE 2 – CUSTOMISED DYNAMIC AMM POOL
    // ══════════════════════════════════════════════════════════════════════

    /// Create the AMM pool.  Sets initial oracle price and deviation guard-rail.
    /// Only the operator can call this.
    pub fn initialize_pool(
        ctx: Context<InitializePool>,
        initial_target_price: u64,
        max_price_deviation: u64, // BPS, e.g. 1_000 = 10 %
    ) -> Result<()> {
        require!(
            initial_target_price > 0 && initial_target_price < PRICE_SCALE,
            PreStocksError::InvalidTargetPrice
        );
        require!(max_price_deviation > 0 && max_price_deviation <= BPS as u64);

        let pool = &mut ctx.accounts.pool;
        pool.operator            = ctx.accounts.operator.key();
        pool.w_asset_mint        = ctx.accounts.w_asset_mint.key();
        pool.usdc_mint           = ctx.accounts.usdc_mint.key();
        pool.w_asset_vault       = ctx.accounts.pool_w_asset_vault.key();
        pool.usdc_vault          = ctx.accounts.pool_usdc_vault.key();
        pool.lp_mint             = ctx.accounts.lp_mint.key();
        pool.target_price        = initial_target_price;
        pool.max_price_deviation = max_price_deviation;
        pool.settled             = false;
        pool.final_price         = 0;
        pool.lp_supply           = 0;
        pool.bump                = ctx.bumps.pool;
        pool.lp_mint_bump        = ctx.bumps.lp_mint;
        pool.w_asset_vault_bump  = ctx.bumps.pool_w_asset_vault;
        pool.usdc_vault_bump     = ctx.bumps.pool_usdc_vault;

        msg!(
            "Pool initialised: target_price={} max_dev_bps={}",
            initial_target_price,
            max_price_deviation
        );
        Ok(())
    }

    /// Market-maker deposits w_asset + USDC proportional to current oracle
    /// price and receives LP tokens.
    ///
    /// LP minted = geometric mean of deposits, scaled by LP_SCALE (first add)
    /// or proportional to existing LP supply (subsequent adds).
    pub fn add_liquidity(
        ctx: Context<AddLiquidity>,
        w_asset_amount: u64,
        usdc_amount: u64,
        min_lp_out: u64,
    ) -> Result<()> {
        require!(!ctx.accounts.pool.settled, PreStocksError::MarketSettled);
        require!(
            ctx.accounts.operator.key() == ctx.accounts.pool.operator,
            PreStocksError::Unauthorized
        );
        require!(w_asset_amount > 0 && usdc_amount > 0, PreStocksError::ZeroAmount);

        let pool            = &mut ctx.accounts.pool;
        let w_reserve       = ctx.accounts.pool_w_asset_vault.amount;
        let u_reserve       = ctx.accounts.pool_usdc_vault.amount;
        let current_supply  = pool.lp_supply;

        // ── LP tokens to mint ─────────────────────────────────────────────
        let lp_mint_amount: u64 = if current_supply == 0 {
            // First deposit: geometric mean of both amounts.
            isqrt((w_asset_amount as u128).saturating_mul(usdc_amount as u128)) as u64
        } else {
            // Subsequent deposits: proportion of the smaller ratio.
            let w_ratio = (w_asset_amount as u128)
                .saturating_mul(current_supply as u128)
                .checked_div(w_reserve as u128).ok_or(error!(PreStocksError::MathOverflow))?;
            let u_ratio = (usdc_amount as u128)
                .saturating_mul(current_supply as u128)
                .checked_div(u_reserve as u128).ok_or(error!(PreStocksError::MathOverflow))?;
            w_ratio.min(u_ratio) as u64
        };

        require!(lp_mint_amount >= min_lp_out, PreStocksError::SlippageExceeded);
        require!(lp_mint_amount > 0, PreStocksError::ZeroLpAmount);

        // ── Transfer tokens into pool vaults ──────────────────────────────
        let w_mint_key    = pool.w_asset_mint;
        let usdc_mint_key = pool.usdc_mint;

        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.provider_w_asset.to_account_info(),
                    to:        ctx.accounts.pool_w_asset_vault.to_account_info(),
                    authority: ctx.accounts.operator.to_account_info(),
                },
            ),
            w_asset_amount,
        )?;
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.provider_usdc.to_account_info(),
                    to:        ctx.accounts.pool_usdc_vault.to_account_info(),
                    authority: ctx.accounts.operator.to_account_info(),
                },
            ),
            usdc_amount,
        )?;

        // ── Mint LP tokens to provider ────────────────────────────────────
        let pool_key  = pool.key();
        let lp_bump   = pool.lp_mint_bump;
        let pool_seeds: &[&[u8]] = &[b"amm_pool", w_mint_key.as_ref(), usdc_mint_key.as_ref(), &[pool.bump]];

        token::mint_to(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                MintTo {
                    mint:      ctx.accounts.lp_mint.to_account_info(),
                    to:        ctx.accounts.provider_lp.to_account_info(),
                    authority: ctx.accounts.pool.to_account_info(),
                },
                &[pool_seeds],
            ),
            lp_mint_amount,
        )?;

        pool.lp_supply = pool
            .lp_supply
            .checked_add(lp_mint_amount)
            .ok_or(error!(PreStocksError::MathOverflow))?;

        msg!(
            "add_liquidity: w={} usdc={} lp_minted={}",
            w_asset_amount, usdc_amount, lp_mint_amount
        );
        Ok(())
    }

    /// Market-maker burns LP tokens and receives proportional reserves back.
    pub fn remove_liquidity(
        ctx: Context<RemoveLiquidity>,
        lp_amount: u64,
        min_w_asset_out: u64,
        min_usdc_out: u64,
    ) -> Result<()> {
        require!(
            ctx.accounts.operator.key() == ctx.accounts.pool.operator,
            PreStocksError::Unauthorized
        );
        require!(lp_amount > 0, PreStocksError::ZeroLpAmount);

        let pool       = &mut ctx.accounts.pool;
        let w_reserve  = ctx.accounts.pool_w_asset_vault.amount as u128;
        let u_reserve  = ctx.accounts.pool_usdc_vault.amount as u128;
        let lp_supply  = pool.lp_supply as u128;
        let lp_in      = lp_amount as u128;

        require!(lp_in <= lp_supply, PreStocksError::InsufficientLpTokens);

        let w_out = (w_reserve.saturating_mul(lp_in))
            .checked_div(lp_supply).ok_or(error!(PreStocksError::MathOverflow))? as u64;
        let u_out = (u_reserve.saturating_mul(lp_in))
            .checked_div(lp_supply).ok_or(error!(PreStocksError::MathOverflow))? as u64;

        require!(w_out >= min_w_asset_out, PreStocksError::SlippageExceeded);
        require!(u_out >= min_usdc_out, PreStocksError::SlippageExceeded);

        let w_mint_key    = pool.w_asset_mint;
        let usdc_mint_key = pool.usdc_mint;
        let pool_seeds: &[&[u8]] = &[b"amm_pool", w_mint_key.as_ref(), usdc_mint_key.as_ref(), &[pool.bump]];

        // ── Burn LP tokens ────────────────────────────────────────────────
        token::burn(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Burn {
                    mint:      ctx.accounts.lp_mint.to_account_info(),
                    from:      ctx.accounts.provider_lp.to_account_info(),
                    authority: ctx.accounts.operator.to_account_info(),
                },
            ),
            lp_amount,
        )?;

        // ── Return underlying tokens ──────────────────────────────────────
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.pool_w_asset_vault.to_account_info(),
                    to:        ctx.accounts.provider_w_asset.to_account_info(),
                    authority: ctx.accounts.pool.to_account_info(),
                },
                &[pool_seeds],
            ),
            w_out,
        )?;
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.pool_usdc_vault.to_account_info(),
                    to:        ctx.accounts.provider_usdc.to_account_info(),
                    authority: ctx.accounts.pool.to_account_info(),
                },
                &[pool_seeds],
            ),
            u_out,
        )?;

        pool.lp_supply = pool
            .lp_supply
            .checked_sub(lp_amount)
            .ok_or(error!(PreStocksError::MathOverflow))?;

        msg!("remove_liquidity: lp_burned={} w_out={} usdc_out={}", lp_amount, w_out, u_out);
        Ok(())
    }

    /// User sells w_asset → receives USDC.
    pub fn swap_w_asset_for_usdc(
        ctx: Context<Swap>,
        amount_in: u64,
        min_amount_out: u64,
    ) -> Result<()> {
        let pool = &ctx.accounts.pool;
        require!(!pool.settled, PreStocksError::MarketSettled);

        let amount_out = get_amount_out(
            ctx.accounts.pool_w_asset_vault.amount,
            ctx.accounts.pool_usdc_vault.amount,
            amount_in,
            pool.target_price,
            true, // selling w_asset
        )?;
        require!(amount_out >= min_amount_out, PreStocksError::SlippageExceeded);

        let w_mint_key    = pool.w_asset_mint;
        let usdc_mint_key = pool.usdc_mint;
        let pool_seeds: &[&[u8]] = &[b"amm_pool", w_mint_key.as_ref(), usdc_mint_key.as_ref(), &[pool.bump]];

        // w_asset: user → pool
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.user_w_asset.to_account_info(),
                    to:        ctx.accounts.pool_w_asset_vault.to_account_info(),
                    authority: ctx.accounts.user.to_account_info(),
                },
            ),
            amount_in,
        )?;

        // USDC: pool → user
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.pool_usdc_vault.to_account_info(),
                    to:        ctx.accounts.user_usdc.to_account_info(),
                    authority: ctx.accounts.pool.to_account_info(),
                },
                &[pool_seeds],
            ),
            amount_out,
        )?;

        msg!("swap w→usdc: in={} out={}", amount_in, amount_out);
        Ok(())
    }

    /// User spends USDC → receives w_asset.
    pub fn swap_usdc_for_w_asset(
        ctx: Context<Swap>,
        amount_in: u64,
        min_amount_out: u64,
    ) -> Result<()> {
        let pool = &ctx.accounts.pool;
        require!(!pool.settled, PreStocksError::MarketSettled);

        let amount_out = get_amount_out(
            ctx.accounts.pool_w_asset_vault.amount,
            ctx.accounts.pool_usdc_vault.amount,
            amount_in,
            pool.target_price,
            false, // buying w_asset with USDC
        )?;
        require!(amount_out >= min_amount_out, PreStocksError::SlippageExceeded);

        let w_mint_key    = pool.w_asset_mint;
        let usdc_mint_key = pool.usdc_mint;
        let pool_seeds: &[&[u8]] = &[b"amm_pool", w_mint_key.as_ref(), usdc_mint_key.as_ref(), &[pool.bump]];

        // USDC: user → pool
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.user_usdc.to_account_info(),
                    to:        ctx.accounts.pool_usdc_vault.to_account_info(),
                    authority: ctx.accounts.user.to_account_info(),
                },
            ),
            amount_in,
        )?;

        // w_asset: pool → user
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.pool_w_asset_vault.to_account_info(),
                    to:        ctx.accounts.user_w_asset.to_account_info(),
                    authority: ctx.accounts.pool.to_account_info(),
                },
                &[pool_seeds],
            ),
            amount_out,
        )?;

        msg!("swap usdc→w: in={} out={}", amount_in, amount_out);
        Ok(())
    }

    // ══════════════════════════════════════════════════════════════════════
    // MODULE 3 – ORACLE CALIBRATION & SETTLEMENT
    // ══════════════════════════════════════════════════════════════════════

    /// Off-chain oracle system calls this to update the pool's target price.
    ///
    /// Guard-rail: the magnitude of the change may not exceed
    /// `pool.max_price_deviation` (BPS) relative to the current target.
    /// This prevents fat-finger or compromised-key disasters.
    pub fn update_target_price(
        ctx: Context<OracleUpdate>,
        new_target_price: u64,
    ) -> Result<()> {
        require!(
            ctx.accounts.operator.key() == ctx.accounts.pool.operator,
            PreStocksError::Unauthorized
        );
        require!(!ctx.accounts.pool.settled, PreStocksError::MarketSettled);
        require!(
            new_target_price > 0 && new_target_price < PRICE_SCALE,
            PreStocksError::InvalidTargetPrice
        );

        let pool = &mut ctx.accounts.pool;
        let old  = pool.target_price as u128;
        let new_ = new_target_price as u128;
        let max_dev = pool.max_price_deviation as u128; // BPS

        // magnitude check: |new - old| / old <= max_dev / 10_000
        let magnitude_bps = if new_ >= old {
            new_.saturating_sub(old).saturating_mul(10_000).checked_div(old).unwrap_or(u128::MAX)
        } else {
            old.saturating_sub(new_).saturating_mul(10_000).checked_div(old).unwrap_or(u128::MAX)
        };

        require!(magnitude_bps <= max_dev, PreStocksError::PriceUpdateTooLarge);

        msg!(
            "oracle update: {} → {}  (dev={} bps)",
            pool.target_price, new_target_price, magnitude_bps
        );
        pool.target_price = new_target_price;
        Ok(())
    }

    /// Called by the operator once the underlying Polymarket event resolves.
    ///
    /// `final_outcome_price` MUST be exactly 0 (NO outcome wins) or
    /// PRICE_SCALE == 1_000_000 (YES outcome wins).
    ///
    /// Effect: sets `pool.settled = true`, records `final_price`, and freezes
    /// all further swaps and oracle updates.  Users may now call
    /// `claim_settlement` to redeem w_asset for USDC.
    pub fn settle_market(
        ctx: Context<OracleUpdate>,
        final_outcome_price: u64,
    ) -> Result<()> {
        require!(
            ctx.accounts.operator.key() == ctx.accounts.pool.operator,
            PreStocksError::Unauthorized
        );
        require!(!ctx.accounts.pool.settled, PreStocksError::MarketSettled);
        require!(
            final_outcome_price == 0 || final_outcome_price == PRICE_SCALE,
            PreStocksError::InvalidOutcome
        );

        let pool = &mut ctx.accounts.pool;
        pool.settled     = true;
        pool.final_price = final_outcome_price;
        pool.target_price = final_outcome_price; // align oracle to final price

        msg!(
            "Market settled: final_price={} ({})",
            final_outcome_price,
            if final_outcome_price == PRICE_SCALE { "YES wins" } else { "NO wins" }
        );
        Ok(())
    }

    /// After settlement, token holders burn their w_asset to receive their
    /// proportional USDC payout from the pool.
    ///
    /// Payout per token =
    ///   `final_price / PRICE_SCALE * amount` USDC
    ///
    /// If final_price == PRICE_SCALE (YES): each token == 1 USDC.
    /// If final_price == 0          (NO) : each token == 0 USDC (worthless).
    pub fn claim_settlement(
        ctx: Context<ClaimSettlement>,
        w_asset_amount: u64,
    ) -> Result<()> {
        let pool = &ctx.accounts.pool;
        require!(pool.settled, PreStocksError::MarketNotSettled);
        require!(w_asset_amount > 0, PreStocksError::ZeroAmount);

        let payout_usdc = (w_asset_amount as u128)
            .checked_mul(pool.final_price as u128)
            .ok_or(error!(PreStocksError::MathOverflow))?
            .checked_div(PRICE_SCALE as u128)
            .ok_or(error!(PreStocksError::MathOverflow))? as u64;

        // Burn the user's w_asset (user signs; no mint-authority needed for burn).
        token::burn(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Burn {
                    mint:      ctx.accounts.w_asset_mint.to_account_info(),
                    from:      ctx.accounts.user_w_asset.to_account_info(),
                    authority: ctx.accounts.user.to_account_info(),
                },
            ),
            w_asset_amount,
        )?;

        // Transfer USDC payout from pool vault to user (pool PDA signs).
        if payout_usdc > 0 {
            let w_mint_key    = pool.w_asset_mint;
            let usdc_mint_key = pool.usdc_mint;
            let pool_seeds: &[&[u8]] = &[
                b"amm_pool",
                w_mint_key.as_ref(),
                usdc_mint_key.as_ref(),
                &[pool.bump],
            ];
            token::transfer(
                CpiContext::new_with_signer(
                    ctx.accounts.token_program.to_account_info(),
                    Transfer {
                        from:      ctx.accounts.pool_usdc_vault.to_account_info(),
                        to:        ctx.accounts.user_usdc.to_account_info(),
                        authority: ctx.accounts.pool.to_account_info(),
                    },
                    &[pool_seeds],
                ),
                payout_usdc,
            )?;
        }

        msg!(
            "claim_settlement: burned={} w_asset  paid={} USDC",
            w_asset_amount, payout_usdc
        );
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Account validation structs
// ─────────────────────────────────────────────────────────────────────────────

// ── Module 1 ──────────────────────────────────────────────────────────────────

#[derive(Accounts)]
pub struct InitializeVault<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,

    /// Existing Polymarket outcome-token mint (provided by Polymarket).
    pub underlying_mint: Account<'info, Mint>,

    /// VaultAccount PDA: seeds = ["vault", underlying_mint].
    #[account(
        init,
        payer  = operator,
        space  = VaultAccount::LEN,
        seeds  = [b"vault", underlying_mint.key().as_ref()],
        bump,
    )]
    pub vault: Account<'info, VaultAccount>,

    /// w_asset Mint PDA: seeds = ["w_asset_mint", vault].
    /// Mint authority == vault PDA so only the vault can sign mint/freeze.
    #[account(
        init,
        payer        = operator,
        mint::decimals  = 6,
        mint::authority = vault,
        seeds        = [b"w_asset_mint", vault.key().as_ref()],
        bump,
    )]
    pub w_asset_mint: Account<'info, Mint>,

    /// ATA for the vault to hold deposited underlying tokens.
    #[account(
        init_if_needed,
        payer                  = operator,
        associated_token::mint     = underlying_mint,
        associated_token::authority = vault,
    )]
    pub vault_underlying: Account<'info, TokenAccount>,

    pub system_program:     Program<'info, System>,
    pub token_program:      Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub rent:               Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct DepositAndMint<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,

    #[account(
        mut,
        seeds = [b"vault", vault.underlying_mint.as_ref()],
        bump  = vault.bump,
        has_one = operator @ PreStocksError::Unauthorized,
    )]
    pub vault: Account<'info, VaultAccount>,

    /// w_asset mint (vault is its mint authority).
    #[account(
        mut,
        seeds = [b"w_asset_mint", vault.key().as_ref()],
        bump  = vault.w_asset_mint_bump,
    )]
    pub w_asset_mint: Account<'info, Mint>,

    /// Operator's underlying-token account (debit source).
    #[account(
        mut,
        token::mint = vault.underlying_mint,
    )]
    pub operator_underlying: Account<'info, TokenAccount>,

    /// Vault's underlying-token ATA (credit destination).
    #[account(
        mut,
        associated_token::mint      = underlying_mint,
        associated_token::authority = vault,
    )]
    pub vault_underlying: Account<'info, TokenAccount>,

    /// Convenience reference for the ATA constraint above.
    pub underlying_mint: Account<'info, Mint>,

    /// Operator's w_asset token account (receives minted tokens).
    #[account(
        mut,
        token::mint = w_asset_mint,
    )]
    pub operator_w_asset: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
}

// ── Module 2 ──────────────────────────────────────────────────────────────────

#[derive(Accounts)]
pub struct InitializePool<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,

    /// Accepts the w_asset mint created by the vault.
    pub w_asset_mint: Account<'info, Mint>,

    /// Quote-asset mint (USDC recommended, 6 decimals).
    pub usdc_mint: Account<'info, Mint>,

    /// AmmPool PDA: seeds = ["amm_pool", w_asset_mint, usdc_mint].
    #[account(
        init,
        payer = operator,
        space = AmmPool::LEN,
        seeds = [b"amm_pool", w_asset_mint.key().as_ref(), usdc_mint.key().as_ref()],
        bump,
    )]
    pub pool: Account<'info, AmmPool>,

    /// LP token mint: seeds = ["lp_mint", pool].
    #[account(
        init,
        payer           = operator,
        mint::decimals  = 6,
        mint::authority = pool,
        seeds           = [b"lp_mint", pool.key().as_ref()],
        bump,
    )]
    pub lp_mint: Account<'info, Mint>,

    /// Pool-owned w_asset vault: seeds = ["pool_w", pool].
    #[account(
        init,
        payer            = operator,
        token::mint      = w_asset_mint,
        token::authority = pool,
        seeds            = [b"pool_w", pool.key().as_ref()],
        bump,
    )]
    pub pool_w_asset_vault: Account<'info, TokenAccount>,

    /// Pool-owned USDC vault: seeds = ["pool_u", pool].
    #[account(
        init,
        payer            = operator,
        token::mint      = usdc_mint,
        token::authority = pool,
        seeds            = [b"pool_u", pool.key().as_ref()],
        bump,
    )]
    pub pool_usdc_vault: Account<'info, TokenAccount>,

    pub system_program: Program<'info, System>,
    pub token_program:  Program<'info, Token>,
    pub rent:           Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct AddLiquidity<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,

    #[account(
        mut,
        seeds = [b"amm_pool", pool.w_asset_mint.as_ref(), pool.usdc_mint.as_ref()],
        bump  = pool.bump,
        has_one = operator @ PreStocksError::Unauthorized,
    )]
    pub pool: Account<'info, AmmPool>,

    #[account(
        mut,
        seeds = [b"lp_mint", pool.key().as_ref()],
        bump  = pool.lp_mint_bump,
    )]
    pub lp_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"pool_w", pool.key().as_ref()],
        bump  = pool.w_asset_vault_bump,
    )]
    pub pool_w_asset_vault: Account<'info, TokenAccount>,

    #[account(
        mut,
        seeds = [b"pool_u", pool.key().as_ref()],
        bump  = pool.usdc_vault_bump,
    )]
    pub pool_usdc_vault: Account<'info, TokenAccount>,

    /// Operator's w_asset account (source).
    #[account(mut, token::mint = pool.w_asset_mint)]
    pub provider_w_asset: Account<'info, TokenAccount>,

    /// Operator's USDC account (source).
    #[account(mut, token::mint = pool.usdc_mint)]
    pub provider_usdc: Account<'info, TokenAccount>,

    /// Operator's LP token account (destination).
    #[account(mut, token::mint = lp_mint)]
    pub provider_lp: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RemoveLiquidity<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,

    #[account(
        mut,
        seeds = [b"amm_pool", pool.w_asset_mint.as_ref(), pool.usdc_mint.as_ref()],
        bump  = pool.bump,
        has_one = operator @ PreStocksError::Unauthorized,
    )]
    pub pool: Account<'info, AmmPool>,

    #[account(
        mut,
        seeds = [b"lp_mint", pool.key().as_ref()],
        bump  = pool.lp_mint_bump,
    )]
    pub lp_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"pool_w", pool.key().as_ref()],
        bump  = pool.w_asset_vault_bump,
    )]
    pub pool_w_asset_vault: Account<'info, TokenAccount>,

    #[account(
        mut,
        seeds = [b"pool_u", pool.key().as_ref()],
        bump  = pool.usdc_vault_bump,
    )]
    pub pool_usdc_vault: Account<'info, TokenAccount>,

    #[account(mut, token::mint = pool.w_asset_mint)]
    pub provider_w_asset: Account<'info, TokenAccount>,

    #[account(mut, token::mint = pool.usdc_mint)]
    pub provider_usdc: Account<'info, TokenAccount>,

    #[account(mut, token::mint = lp_mint)]
    pub provider_lp: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

/// Shared account set for both swap instructions (direction controlled by code).
#[derive(Accounts)]
pub struct Swap<'info> {
    pub user: Signer<'info>,

    #[account(
        mut,
        seeds = [b"amm_pool", pool.w_asset_mint.as_ref(), pool.usdc_mint.as_ref()],
        bump  = pool.bump,
    )]
    pub pool: Account<'info, AmmPool>,

    #[account(
        mut,
        seeds = [b"pool_w", pool.key().as_ref()],
        bump  = pool.w_asset_vault_bump,
    )]
    pub pool_w_asset_vault: Account<'info, TokenAccount>,

    #[account(
        mut,
        seeds = [b"pool_u", pool.key().as_ref()],
        bump  = pool.usdc_vault_bump,
    )]
    pub pool_usdc_vault: Account<'info, TokenAccount>,

    /// User's w_asset token account.
    #[account(mut, token::mint = pool.w_asset_mint)]
    pub user_w_asset: Account<'info, TokenAccount>,

    /// User's USDC token account.
    #[account(mut, token::mint = pool.usdc_mint)]
    pub user_usdc: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

// ── Module 3 ──────────────────────────────────────────────────────────────────

#[derive(Accounts)]
pub struct OracleUpdate<'info> {
    pub operator: Signer<'info>,

    #[account(
        mut,
        seeds = [b"amm_pool", pool.w_asset_mint.as_ref(), pool.usdc_mint.as_ref()],
        bump  = pool.bump,
        has_one = operator @ PreStocksError::Unauthorized,
    )]
    pub pool: Account<'info, AmmPool>,
}

#[derive(Accounts)]
pub struct ClaimSettlement<'info> {
    pub user: Signer<'info>,

    #[account(
        mut,
        seeds = [b"amm_pool", pool.w_asset_mint.as_ref(), pool.usdc_mint.as_ref()],
        bump  = pool.bump,
    )]
    pub pool: Account<'info, AmmPool>,

    /// w_asset mint (needed for the burn CPI).
    #[account(mut, address = pool.w_asset_mint)]
    pub w_asset_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"pool_u", pool.key().as_ref()],
        bump  = pool.usdc_vault_bump,
    )]
    pub pool_usdc_vault: Account<'info, TokenAccount>,

    /// User's w_asset account (tokens will be burned here).
    #[account(mut, token::mint = pool.w_asset_mint)]
    pub user_w_asset: Account<'info, TokenAccount>,

    /// User's USDC account (settlement proceeds credited here).
    #[account(mut, token::mint = pool.usdc_mint)]
    pub user_usdc: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

// ─────────────────────────────────────────────────────────────────────────────
// TECHNICAL NOTE — Oracle-Guided Virtual-Curve AMM
// ─────────────────────────────────────────────────────────────────────────────
//
// PROBLEM
// A standard constant-product AMM (x · y = k) is unsuitable for bounded
// prediction-market tokens because:
//   • The curve is symmetric around the current pool ratio — it has no
//     "memory" of the true probability.
//   • Arbitrageurs can drain USDC reserves whenever the Polymarket orderbook
//     disagrees with the on-chain pool price (toxic arbitrage).
//
// SOLUTION — Virtual-Reserve Recentring
//
// On every swap we do NOT run the CPAMM on the raw reserves (x_real, y_real).
// Instead we first compute a pair of *virtual* reserves (x_v, y_v) that:
//
//   (A) Price the w_asset at exactly the oracle target:
//         y_v / x_v  =  target_price / PRICE_SCALE
//
//   (B) Have the same total USD value as the real pool (prevents free money):
//         V  =  x_real · (target_price / PRICE_SCALE)  +  y_real
//         x_v = V · PRICE_SCALE / (2 · target_price)
//         y_v = V / 2
//
// Proof of (A):  y_v / x_v = (V/2) / (V · PRICE_SCALE / (2·target_price))
//                           = target_price / PRICE_SCALE  ✓
//
// The CPAMM swap is then computed on (x_v, y_v):
//   virtual k_v = x_v · y_v
//   selling w → Δy = y_v − k_v / (x_v + Δx)
//   buying  w → Δx = x_v − k_v / (y_v + Δy_in)
//
// The real reserves are updated by the actual token transfer amounts, not by
// the virtual invariant.  This means the curve is continuously "re-centred" at
// each oracle update, eliminating the profitable drift for arbitrageurs while
// preserving AMM accounting (solvency is enforced by capping output at actual
// reserve balances).
//
// DIRECTION-AWARE DYNAMIC FEE
//
// On top of the virtual-curve pricing, we apply a fee that depends on whether
// the swap *stabilises* or *destabilises* relative to the oracle:
//
//   deviation  =  |pool_price − target| / target   (BPS, capped at 50 %)
//
//   stabilising swap (e.g. selling w_asset when pool is overpriced):
//     fee = max(0, BASE_FEE − deviation / 2)   → can be zero (incentive)
//
//   destabilising swap (e.g. buying w_asset when pool is overpriced):
//     fee = BASE_FEE + deviation                → surcharge grows with drift
//
// Combined with the hard post-trade deviation cap (MAX_TRADE_DEV_BPS), this
// ensures:
//   1. The pool can never be pushed >30 % from the oracle in a single tx.
//   2. Arbitrageurs face increasing costs the further they push the price.
//   3. Liquidity providers are compensated for any residual deviation risk.
//
// SETTLEMENT
// When Polymarket resolves, `settle_market` records `final_price` ∈ {0, 1}
// and sets `settled = true`, freezing trading.  `claim_settlement` then lets
// token holders burn their w_asset 1:1 against USDC (if YES wins) or receive
// nothing (if NO wins), mirroring Polymarket's own resolution mechanics.
