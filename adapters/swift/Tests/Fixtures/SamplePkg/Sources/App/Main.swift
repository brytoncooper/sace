import Core

/// Flat 8% sales tax, rounded toward zero.
let salesTax: @Sendable (Money) -> Money = { Money(cents: $0.cents * 8 / 100, currency: $0.currency) }

@main
struct SampleApp {
    static func main() async {
        let ledger = Ledger()
        let items = [Money(cents: 1_250), Money(cents: 8_750)]
        guard let total = checkoutTotal(items, rules: [PercentDiscount(percent: 10)], tax: salesTax) else {
            print("empty cart")
            return
        }
        await ledger.record(total)
        print("TOTAL \(total)")
    }
}
