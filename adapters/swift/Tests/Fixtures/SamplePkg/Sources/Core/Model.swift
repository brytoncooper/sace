/// Currencies the sample ledger understands.
public enum Currency: String, Sendable, Codable, CaseIterable {
    case usd = "USD"
    case eur = "EUR"
}

/// Money in integer minor units (cents), never floating point.
public struct Money: Sendable, Equatable, Hashable, Codable {
    public let cents: Int
    public let currency: Currency

    public init(cents: Int, currency: Currency = .usd) {
        self.cents = cents
        self.currency = currency
    }

    public func adding(_ other: Money) -> Money {
        precondition(currency == other.currency, "currency mismatch")
        return Money(cents: cents + other.cents, currency: currency)
    }
}

extension Money: CustomStringConvertible {
    public var description: String {
        let sign = cents < 0 ? "-" : ""
        let magnitude = cents.magnitude
        let minor = magnitude % 100
        return "\(sign)\(magnitude / 100).\(minor < 10 ? "0" : "")\(minor) \(currency.rawValue)"
    }
}

/// A pricing rule applied to a subtotal. Rules must be safe to share across tasks.
public protocol PriceRule: Sendable {
    func apply(to amount: Money) -> Money
}

/// Takes `percent`% off the amount, rounding the discount toward zero.
public struct PercentDiscount: PriceRule {
    public let percent: Int

    public init(percent: Int) {
        self.percent = percent
    }

    public func apply(to amount: Money) -> Money {
        Money(cents: amount.cents - amount.cents * percent / 100, currency: amount.currency)
    }
}

extension Array where Element == Money {
    /// Sum of same-currency amounts, or `nil` when empty.
    public func total() -> Money? {
        guard let first else { return nil }
        return dropFirst().reduce(first) { $0.adding($1) }
    }
}

/// Applies `rules` in order, then adds `tax(discounted)`. `tax` is `@Sendable` so callers can
/// evaluate checkouts inside a task group.
public func checkoutTotal(
    _ items: [Money],
    rules: [any PriceRule],
    tax: @Sendable (Money) -> Money = { Money(cents: 0, currency: $0.currency) }
) -> Money? {
    guard let subtotal = items.total() else { return nil }
    let discounted = rules.reduce(subtotal) { $1.apply(to: $0) }
    return discounted.adding(tax(discounted))
}

/// Serializes ledger writes across concurrent tasks.
public actor Ledger {
    private var entries: [Money] = []

    public init() {}

    public func record(_ amount: Money) {
        entries.append(amount)
    }

    public var balance: Money? {
        entries.total()
    }
}
