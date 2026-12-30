import { beforeEach, describe, expect, it } from "vitest";

import {
  dismissPlatformAnnouncement,
  platformAnnouncementDismissed,
} from "./platformAnnouncements";

describe("platform announcement dismissal", () => {
  beforeEach(() => window.localStorage.clear());

  it("keeps the last dismissal independently for each account and guest", () => {
    const guest = { version: "announcement_1" };
    const first = { ...guest, accountKey: "a".repeat(64) };
    const second = { ...guest, accountKey: "b".repeat(64) };
    dismissPlatformAnnouncement(guest);
    expect(platformAnnouncementDismissed(guest)).toBe(true);
    expect(platformAnnouncementDismissed(first)).toBe(false);
    dismissPlatformAnnouncement(first);
    expect(platformAnnouncementDismissed(second)).toBe(false);
    dismissPlatformAnnouncement(second);
    expect(platformAnnouncementDismissed({ ...first })).toBe(true);
    const updated = { ...first, version: "announcement_2" };
    expect(platformAnnouncementDismissed(updated)).toBe(false);
    dismissPlatformAnnouncement(updated);
    expect(platformAnnouncementDismissed(updated)).toBe(true);
    expect(platformAnnouncementDismissed(second)).toBe(true);
    expect(platformAnnouncementDismissed(guest)).toBe(true);
  });

  it("ignores malformed local preferences", () => {
    window.localStorage.setItem("const-api.dismissed-platform-announcement.v1", "{");
    expect(platformAnnouncementDismissed({ version: "announcement_1" })).toBe(false);
  });
});
