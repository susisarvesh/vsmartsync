import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { syncResultNotices } from "./syncResult.ts";

describe("syncResultNotices", () => {
  it("describes a queued user as unfinished", () => {
    const notices = syncResultNotices(
      { synced: 0, queued: 2, failedCode: null },
      "Front Door",
      () => "unused",
    );
    assert.equal(notices.length, 1);
    assert.equal(notices[0]?.title, "Users queued for the device");
    assert.equal(
      notices[0]?.description,
      "2 queued for Front Door. They are not on the device yet.",
    );
    assert.equal(notices[0]?.variant, "default");
    assert.equal(notices.some((notice) => notice.title.includes("added")), false);
  });

  it("describes confirmed provisioning separately from queued and failed work", () => {
    const notices = syncResultNotices(
      { synced: 1, queued: 1, failedCode: "MATRIX_AUTH_FAILED" },
      "Front Door",
      (code) => `code ${code}`,
    );
    assert.deepEqual(
      notices.map((notice) => notice.title),
      [
        "Users on the device",
        "Users queued for the device",
        "Some users were not added on the device",
      ],
    );
    assert.equal(notices[0]?.description, "1 confirmed on Front Door.");
    assert.equal(notices[2]?.description, "code MATRIX_AUTH_FAILED");
    assert.equal(notices[2]?.variant, "destructive");
  });
});