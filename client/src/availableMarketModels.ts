import { modelDisplayName } from "./modelPresentation";
import type { MarketModelPrice } from "./MarketPricesModal";
import directoryOperations from "./mediaDirectoryOperations.json";

const mediaOutputs = ["image", "video", "audio"] as const;
type DirectoryOperation = keyof typeof directoryOperations;
export type DirectoryFilter = DirectoryOperation | "all";
export const operationKeys = Object.keys(directoryOperations) as DirectoryOperation[];

type DirectoryTraits = {
  outputs: string[];
  contextTokens?: number | null;
};
export type DirectoryModel = DirectoryTraits & {
  id: string;
  local: string[] | null;
  platform: string[] | null;
  localMedia?: DirectoryTraits;
  platformMedia?: DirectoryTraits;
};

export type PlatformDirectoryEntry = {
  id: string; operations?: string[]; outputs?: string[]; contextTokens?: number;
};

export function mergeMarketDirectory(local: DirectoryModel[], platform: PlatformDirectoryEntry[]): DirectoryModel[] {
  const models = new Map<string, DirectoryModel>(
    local.map((entry) => [entry.id, { ...entry, localMedia: entry }]),
  );
  for (const item of platform) {
    const traits = { outputs: item.outputs ?? [], contextTokens: item.contextTokens };
    const entry = models.get(item.id);
    if (entry) {
      entry.platform = item.operations ?? [];
      entry.platformMedia = traits;
      entry.outputs = [...new Set([...entry.outputs, ...traits.outputs])];
      entry.contextTokens = entry.contextTokens && traits.contextTokens
        ? Math.max(entry.contextTokens, traits.contextTokens) : entry.contextTokens ?? traits.contextTokens;
    } else {
      models.set(item.id, { id: item.id, local: null, platform: item.operations ?? [], ...traits, platformMedia: traits });
    }
  }
  return [...models.values()];
}

export function supportsOperation(operations: string[] | null | undefined, key: DirectoryOperation) {
  return directoryOperations[key].some((op) => operations?.includes(op));
}

function sourceTraits(entry: DirectoryModel, side: "local" | "platform") {
  // Older combined directories only attribute modalities when there is a single source.
  return (side === "local" ? entry.localMedia : entry.platformMedia)
    ?? (entry.local == null || entry.platform == null ? entry : undefined);
}

export function sourceMatches(entry: DirectoryModel | undefined, side: "local" | "platform", purpose: DirectoryFilter) {
  if (entry?.[side] == null) return false;
  if (purpose === "all") return true;
  return supportsOperation(entry[side], purpose);
}

export function modelCapabilities(entry: DirectoryModel | undefined, local: boolean, platform: boolean) {
  const traits = entry && local !== platform ? sourceTraits(entry, local ? "local" : "platform") : entry;
  return {
    contextTokens: traits?.contextTokens,
    operations: operationKeys.filter((op) =>
      (local && supportsOperation(entry?.local, op)) || (platform && supportsOperation(entry?.platform, op))),
    outputs: mediaOutputs.filter((kind) => traits?.outputs?.includes(kind)),
  };
}

export type CatalogEntry = { id: string; market: boolean; directory?: DirectoryModel };

// Both producers use the public request ID. Keep full IDs: equal display
// names from different vendors do not establish a shared price or capability.
export function filterAvailableModels(
  marketIds: readonly string[], directory: readonly DirectoryModel[], purpose: DirectoryFilter,
  query: { query: string | null; sort: string; order: string },
) {
  const rows = new Map<string, CatalogEntry>();
  for (const id of marketIds) rows.set(id, { id, market: true });
  for (const entry of directory) {
    const row = rows.get(entry.id);
    if (row) row.directory = entry;
    else rows.set(entry.id, { id: entry.id, market: false, directory: entry });
  }
  const needle = query.query?.trim().toLowerCase() ?? "";
  const matches = [...rows.values()].filter(({ id, directory }) =>
    (!needle || id.toLowerCase().includes(needle)) &&
    (purpose === "all" || sourceMatches(directory, "local", purpose) || sourceMatches(directory, "platform", purpose)));
  // Keep the server's price/rank order. Unquoted entries follow it. For an
  // explicit name sort, interleave local and market IDs across page boundaries.
  if (query.sort === "model" && query.order !== "default") {
    const direction = query.order === "desc" ? -1 : 1;
    matches.sort((a, b) => {
      const left = modelDisplayName(a.id), right = modelDisplayName(b.id);
      return direction * (left < right ? -1 : left > right ? 1 : 0);
    });
  }
  return { matches, total: rows.size };
}

export function availableModel(entry: CatalogEntry, price?: MarketModelPrice): MarketModelPrice {
  if (price) return { ...price, directory: entry.directory };
  return {
    model: entry.id, directory: entry.directory, directoryOnly: true, currency: "",
    ready_supplier_count: 0, recent: { transaction_count: 0, supplier_count: 0 },
  };
}
