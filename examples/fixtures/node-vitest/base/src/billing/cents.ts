// Rounds a dollar amount to whole cents.
export function roundCents(amount: number): number {
  return Math.floor(amount * 100) / 100;
}

export function total(prices: number[]): number {
  return roundCents(prices.reduce((a, b) => a + b, 0));
}
