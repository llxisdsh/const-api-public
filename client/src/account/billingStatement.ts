import type { BillingPage, BillingRecord, BillingStatement, BillingSummary, BillingTotals } from "./accountTypes";

export type StatementReply = {
  data?: BillingRecord[] | null;
  next_cursor?: string;
  has_more?: boolean;
  older_archived?: boolean;
  revision?: string;
  base?: string;
  not_modified?: boolean;
  delta?: (BillingRecord | number)[];
  totals?: BillingTotals;
  summary?: BillingSummary;
};

// An older server (or older Tauri host) ignores the opt-in and returns data
// without a revision. Do not enable accelerated polling for that response.
export function decodeStatement(
  reply: StatementReply,
  previous: BillingStatement | undefined,
  limit: number,
): BillingStatement | BillingPage | undefined {
  if (!reply || typeof reply !== "object") return;
  if (reply.not_modified === true) {
    return Object.keys(reply).length === 1 ? previous : undefined;
  }
  const next = reply.next_cursor || undefined;
  const navigation = {
    next_cursor: next,
    has_more: reply.has_more ?? Boolean(next),
    older_archived: reply.older_archived === true,
  };
  if (reply.revision === undefined && reply.delta === undefined && reply.base === undefined) {
    if (reply.data !== null && !Array.isArray(reply.data)) return;
    return { items: reply.data ?? [], ...navigation };
  }
  if (typeof reply.revision !== "string" || !/^[\w-]{1,64}$/.test(reply.revision)
      || typeof reply.next_cursor !== "string" || reply.has_more !== Boolean(next)
      || typeof reply.older_archived !== "boolean") return;
  const patch = reply.delta !== undefined;
  if (patch && (!previous || reply.base !== previous.revision || reply.data !== undefined)) return;
  if (!patch && reply.base !== undefined) return;
  const rows = patch ? reply.delta : reply.data;
  if (!Array.isArray(rows) || rows.length > limit) return;
  const items: BillingRecord[] = [];
  const seen = new Set<string>();
  for (const row of rows) {
    const item = typeof row === "number" ? (patch && Number.isInteger(row) && previous?.items[row]) : row;
    if (!item || typeof item.id !== "string" || !item.id || seen.has(item.id)
        || (item.direction !== "usage" && item.direction !== "supply")
        || (item.model !== undefined && typeof item.model !== "string")
        || typeof item.created_at !== "string" || typeof item.status !== "string" || !Number.isFinite(item.amount)) return;
    seen.add(item.id);
    items.push(item);
  }
  const summary = patch && reply.summary === undefined ? previous?.summary : reply.summary;
  const totals = patch && reply.totals === undefined ? previous?.totals : reply.totals;
  if (!summary || !Number.isFinite(summary.usage_balance) || !Number.isFinite(summary.display_cny_per_usd)
      || !Number.isFinite(summary.supplier_funds?.available) || !Number.isFinite(summary.supplier_funds?.pending)
      || (summary.supplier_funds.held !== undefined && !Number.isFinite(summary.supplier_funds.held))
      || !Number.isFinite(summary.supplier_funds?.withdrawn) || !totals
      || !Number.isFinite(totals.usage) || !Number.isFinite(totals.supply)) return;
  return { items, ...navigation, revision: reply.revision, summary, totals };
}
