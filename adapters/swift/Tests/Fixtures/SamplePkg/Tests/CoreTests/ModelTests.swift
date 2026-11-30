import XCTest
@testable import Core

#if canImport(Testing)
import Testing
#endif

final class ModelTests: XCTestCase {
    func testAddingSameCurrency() {
        XCTAssertEqual(Money(cents: 150).adding(Money(cents: 250)), Money(cents: 400))
    }

    func testDescriptionPadsMinorUnits() {
        XCTAssertEqual(Money(cents: 1_205).description, "12.05 USD")
        XCTAssertEqual(Money(cents: -50, currency: .eur).description, "-0.50 EUR")
    }

    func testLedgerBalance() async {
        let ledger = Ledger()
        await ledger.record(Money(cents: 100))
        await ledger.record(Money(cents: 23))
        let balance = await ledger.balance
        XCTAssertEqual(balance, Money(cents: 123))
    }
}

extension ModelTests {
    func testEmptyTotalIsNil() {
        XCTAssertNil([Money]().total())
    }
}

#if canImport(Testing)
@Suite("Checkout")
struct CheckoutTests {
    @Test("discount, then 8% tax")
    func discountThenTax() {
        let tax: @Sendable (Money) -> Money = { Money(cents: $0.cents * 8 / 100, currency: $0.currency) }
        let items = [Money(cents: 1_250), Money(cents: 8_750)]
        let total = checkoutTotal(items, rules: [PercentDiscount(percent: 10)], tax: tax)
        #expect(total == Money(cents: 9_720))
    }

    @Test(arguments: [0, 10, 50, 100])
    func discountNeverIncreasesPrice(percent: Int) {
        let price = Money(cents: 1_000)
        #expect(PercentDiscount(percent: percent).apply(to: price).cents <= price.cents)
    }

    @Test
    func concurrentRecordsAreSerialized() async {
        let ledger = Ledger()
        await withTaskGroup(of: Void.self) { group in
            for cents in 1...10 {
                group.addTask { @Sendable in
                    await ledger.record(Money(cents: cents))
                }
            }
        }
        let balance = await ledger.balance
        #expect(balance == Money(cents: 55))
    }
}
#endif
