import Foundation
import Testing

@testable import AgentBurn

@Test func claudeAccountSurvivesArchivalProjection() throws {
  let report = try JSONDecoder().decode(
    SummaryReport.self,
    from: Data(
      """
      {"totals":{"totalCost":0,"totalTokens":0},"agents":[],"models":[],"claudeAccount":{"sessionUsedPercent":18,"weeklyUsedPercent":9,"weeklyResetsAtMs":1790000000000,"scoped":[{"name":"Fable","usedPercent":15}],"extraEnabled":true,"extraUsedUSD":25,"extraLimitUSD":1000,"extraUsedPercent":2.5}}
      """.utf8))
  let projected = MetricsArchive().report(period: .all, live: report)
  #expect(projected.claudeAccount?.sessionUsedPercent == 18)
  #expect(projected.claudeAccount?.weeklyUsedPercent == 9)
  #expect(projected.claudeAccount?.scoped.first?.name == "Fable")
  #expect(projected.claudeAccount?.extraUsedUSD == 25)
}

@Test func claudeRemainingUsesWeeklyMeterWhenForecastIsMissing() throws {
  let account = try JSONDecoder().decode(
    ClaudeAccount.self,
    from: Data(#"{"weeklyUsedPercent":12,"scoped":[]}"#.utf8))
  #expect(
    remainingQuota(for: .claude, forecast: nil, cursorAccount: nil, claudeAccount: account) == 88)
}

@Test func extraUsagePercentFallsBackToUsedOverLimit() {
  let account = ClaudeAccount(extraUsedUSD: 25, extraLimitUSD: 1000)
  #expect(extraUsedPercent(account) == 2.5)
}

@Test func remainingToneWarnsOnlyWhenLittleIsLeft() {
  #expect(BurnTheme.remainingTone(100) == .green)
  #expect(BurnTheme.remainingTone(35) == .green)
  #expect(BurnTheme.remainingTone(34.9) == .orange)
  #expect(BurnTheme.remainingTone(15) == .orange)
  #expect(BurnTheme.remainingTone(14.9) == BurnTheme.behind)
}

@Test func claudeSwapAccountsSurviveArchivalProjection() throws {
  let report = try JSONDecoder().decode(
    SummaryReport.self,
    from: Data(
      """
      {"totals":{"totalCost":0,"totalTokens":0},"agents":[],"models":[],"claudeAccounts":[{"number":1,"email":"one@example.com","alias":null,"active":true,"error":"http-429","weeklyUsedPercent":73,"scoped":[{"name":"Fable","usedPercent":100}],"stale":true},{"number":2,"email":"two@example.com","alias":"perso","active":false,"weeklyUsedPercent":89,"weeklyResetsAtMs":1794549600602,"scoped":[],"spendUsed":1.45,"spendLimit":250,"spendCurrency":"EUR","stale":false}]}
      """.utf8))
  let accounts = MetricsArchive().report(period: .all, live: report).claudeAccounts ?? []
  #expect(accounts.map(\.email) == ["one@example.com", "two@example.com"])
  #expect(accounts[0].active && accounts[0].stale && accounts[0].error == "http-429")
  #expect(accounts[1].name == "perso")
  #expect(accounts[0].name == "one@example.com")
  #expect(accounts[1].weeklyUsedPercent == 89)
  #expect(accounts[1].spendCurrency == "EUR")
}
