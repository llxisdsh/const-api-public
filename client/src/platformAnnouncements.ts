const dismissedAnnouncementStorageKey = "const-api.dismissed-platform-announcement.v1";
export const platformAnnouncementNoticeKey = "platform_announcement";

export type AnnouncementIdentity = {
  version: string;
  accountKey?: string;
};

function storageKey(accountKey?: string): string {
  // The old device-wide preference is only attributable to a guest.
  return accountKey ? `${dismissedAnnouncementStorageKey}.${accountKey}` : dismissedAnnouncementStorageKey;
}

function browserStorage(): Storage | undefined {
  return typeof window === "undefined" ? undefined : window.localStorage;
}

export function platformAnnouncementDismissed(
  { version, accountKey }: AnnouncementIdentity,
  storage: Storage | undefined = browserStorage(),
): boolean {
  if (!storage || !version) return false;
  try {
    const parsed = JSON.parse(storage.getItem(storageKey(accountKey)) ?? "null") as Partial<AnnouncementIdentity> | null;
    return parsed?.version === version;
  } catch {
    return false;
  }
}

export function dismissPlatformAnnouncement(
  { version, accountKey }: AnnouncementIdentity,
  storage: Storage | undefined = browserStorage(),
): void {
  if (!storage || !version) return;
  try {
    storage.setItem(storageKey(accountKey), JSON.stringify({ version }));
  } catch {
    // UI preferences are best-effort; closing the active card still succeeds.
  }
}
