//! Tiền tệ và số tiền nguyên.
//!
//! Quy tắc (PHAN-TICH mục 12.3): tiền luôn là `i64` đơn vị nhỏ (minor unit) +
//! mã tiền tệ ISO 4217. Không dùng `f32`/`f64` cho học phí hay điểm.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// Mã tiền tệ ISO 4217 mà core hỗ trợ sẵn. Có thể mở rộng thêm bằng
/// `#[non_exhaustive]`; addon tài chính dùng bảng mã riêng nếu cần.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[non_exhaustive]
pub enum Currency {
    /// Đồng Việt Nam, 0 chữ số thập phân.
    Vnd,
    /// Đô la Mỹ, 2 chữ số thập phân.
    Usd,
    /// Euro, 2 chữ số thập phân.
    Eur,
    /// Yên Nhật, 0 chữ số thập phân.
    Jpy,
    /// Bảng Anh, 2 chữ số thập phân.
    Gbp,
}

impl Currency {
    /// Mã ISO 4217 3 ký tự.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vnd => "VND",
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Jpy => "JPY",
            Self::Gbp => "GBP",
        }
    }

    /// Số chữ số thập phân của đơn vị nhỏ (minor unit exponent).
    pub const fn minor_units(self) -> u32 {
        match self {
            Self::Vnd | Self::Jpy => 0,
            Self::Usd | Self::Eur | Self::Gbp => 2,
        }
    }

    /// Parse mã tiền tệ, không phân biệt hoa thường và bỏ khoảng trắng.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim().to_ascii_uppercase().as_str() {
            "VND" => Ok(Self::Vnd),
            "USD" => Ok(Self::Usd),
            "EUR" => Ok(Self::Eur),
            "JPY" => Ok(Self::Jpy),
            "GBP" => Ok(Self::Gbp),
            other => Err(DomainError::invalid_value("currency", other)),
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Currency {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Số tiền nguyên theo đơn vị nhỏ + tiền tệ.
///
/// Ví dụ `Money::new(150_000, Currency::Vnd)` là 150.000 đồng;
/// `Money::new(1500, Currency::Usd)` là 15,00 USD.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Money {
    amount_minor: i64,
    currency: Currency,
}

impl Money {
    /// Tạo số tiền từ đơn vị nhỏ.
    #[inline]
    pub const fn new(amount_minor: i64, currency: Currency) -> Self {
        Self {
            amount_minor,
            currency,
        }
    }

    /// Số tiền 0 theo tiền tệ cho trước.
    #[inline]
    pub const fn zero(currency: Currency) -> Self {
        Self::new(0, currency)
    }

    /// Giá trị nguyên theo đơn vị nhỏ.
    #[inline]
    pub const fn amount_minor(self) -> i64 {
        self.amount_minor
    }

    /// Mã tiền tệ.
    #[inline]
    pub const fn currency(self) -> Currency {
        self.currency
    }

    /// Có phải số âm hay không.
    #[inline]
    pub const fn is_negative(self) -> bool {
        self.amount_minor < 0
    }

    /// Cộng hai số tiền cùng tiền tệ; lệch tiền tệ hoặc tràn số là lỗi miền.
    pub fn checked_add(self, other: Self) -> Result<Self, DomainError> {
        self.ensure_same_currency(other)?;
        let amount = self
            .amount_minor
            .checked_add(other.amount_minor)
            .ok_or(DomainError::MoneyOverflow)?;
        Ok(Self::new(amount, self.currency))
    }

    /// Trừ hai số tiền cùng tiền tệ; lệch tiền tệ hoặc tràn số là lỗi miền.
    pub fn checked_sub(self, other: Self) -> Result<Self, DomainError> {
        self.ensure_same_currency(other)?;
        let amount = self
            .amount_minor
            .checked_sub(other.amount_minor)
            .ok_or(DomainError::MoneyOverflow)?;
        Ok(Self::new(amount, self.currency))
    }

    /// Nhân số tiền với hệ số nguyên; tràn số là lỗi miền.
    pub fn checked_mul(self, factor: i64) -> Result<Self, DomainError> {
        let amount = self
            .amount_minor
            .checked_mul(factor)
            .ok_or(DomainError::MoneyOverflow)?;
        Ok(Self::new(amount, self.currency))
    }

    /// Đổi dấu; tràn số khi `i64::MIN` là lỗi miền.
    pub fn checked_neg(self) -> Result<Self, DomainError> {
        let amount = self
            .amount_minor
            .checked_neg()
            .ok_or(DomainError::MoneyOverflow)?;
        Ok(Self::new(amount, self.currency))
    }

    fn ensure_same_currency(self, other: Self) -> Result<(), DomainError> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(DomainError::CurrencyMismatch {
                left: self.currency,
                right: other.currency,
            })
        }
    }

    /// Chuỗi thập phân theo đơn vị chính, ví dụ `-1500.50 USD` hoặc `150000 VND`.
    /// Chỉ dùng để hiển thị/log; tính toán luôn trên `amount_minor`.
    pub fn to_decimal_string(self) -> String {
        let digits = self.currency.minor_units();
        if digits == 0 {
            return format!("{} {}", self.amount_minor, self.currency.as_str());
        }
        let sign = if self.amount_minor < 0 { "-" } else { "" };
        let abs = self.amount_minor.unsigned_abs();
        let divisor = 10u64.pow(digits);
        let major = abs / divisor;
        let minor = abs % divisor;
        format!(
            "{sign}{major}.{minor:0width$} {}",
            self.currency.as_str(),
            width = digits as usize
        )
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_decimal_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currency_parse_and_serde() {
        assert_eq!(Currency::parse("vnd").unwrap(), Currency::Vnd);
        assert_eq!("usd".parse::<Currency>().unwrap(), Currency::Usd);
        assert!(Currency::parse("XYZ").is_err());
        assert_eq!(Currency::Vnd.minor_units(), 0);
        assert_eq!(Currency::Usd.minor_units(), 2);
        let json = serde_json::to_string(&Currency::Eur).unwrap();
        assert_eq!(json, "\"EUR\"");
        let back: Currency = serde_json::from_str("\"EUR\"").unwrap();
        assert_eq!(back, Currency::Eur);
        // JSON dùng mã ISO 4217 hoa; chữ thường bị từ chối để tránh dữ liệu mơ hồ.
        assert!(serde_json::from_str::<Currency>("\"eur\"").is_err());
    }

    #[test]
    fn arithmetic_same_currency() {
        let a = Money::new(1500, Currency::Usd);
        let b = Money::new(250, Currency::Usd);
        assert_eq!(a.checked_add(b).unwrap(), Money::new(1750, Currency::Usd));
        assert_eq!(a.checked_sub(b).unwrap(), Money::new(1250, Currency::Usd));
        assert_eq!(b.checked_mul(3).unwrap(), Money::new(750, Currency::Usd));
        assert_eq!(b.checked_neg().unwrap(), Money::new(-250, Currency::Usd));
        assert_eq!(Money::zero(Currency::Vnd).amount_minor(), 0);
    }

    #[test]
    fn currency_mismatch_is_domain_error() {
        let vnd = Money::new(10_000, Currency::Vnd);
        let usd = Money::new(100, Currency::Usd);
        assert!(matches!(
            vnd.checked_add(usd),
            Err(DomainError::CurrencyMismatch { .. })
        ));
        assert!(matches!(
            vnd.checked_sub(usd),
            Err(DomainError::CurrencyMismatch { .. })
        ));
    }

    #[test]
    fn overflow_is_domain_error() {
        let max = Money::new(i64::MAX, Currency::Vnd);
        assert!(matches!(
            max.checked_add(Money::new(1, Currency::Vnd)),
            Err(DomainError::MoneyOverflow)
        ));
        let min = Money::new(i64::MIN, Currency::Vnd);
        assert!(matches!(min.checked_neg(), Err(DomainError::MoneyOverflow)));
        assert!(Money::new(i64::MAX, Currency::Vnd).checked_mul(2).is_err());
    }

    #[test]
    fn decimal_display() {
        assert_eq!(
            Money::new(150_000, Currency::Vnd).to_decimal_string(),
            "150000 VND"
        );
        assert_eq!(
            Money::new(1500, Currency::Usd).to_decimal_string(),
            "15.00 USD"
        );
        assert_eq!(
            Money::new(-250, Currency::Usd).to_decimal_string(),
            "-2.50 USD"
        );
    }

    #[test]
    fn money_serde_round_trip() {
        let money = Money::new(12345, Currency::Vnd);
        let json = serde_json::to_string(&money).unwrap();
        assert_eq!(json, r#"{"amount_minor":12345,"currency":"VND"}"#);
        let back: Money = serde_json::from_str(&json).unwrap();
        assert_eq!(back, money);
    }
}
