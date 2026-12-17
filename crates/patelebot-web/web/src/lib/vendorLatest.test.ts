import { afterEach, describe, expect, it, vi } from "vitest";
import {
  __resetVendorLatestCacheForTests,
  extractVersion,
  fetchNpmLatest,
  fetchVendorLatests,
  isOutdated,
  npmPackageForVendor,
} from "./vendorLatest";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
  __resetVendorLatestCacheForTests();
  vi.restoreAllMocks();
});

describe("npmPackageForVendor", () => {
  // Pi ships as a standalone binary with no npm package, so the (dormant)
  // npm-update decoration never resolves a package for any vendor.
  it("resolves no npm package for pi", () => {
    expect(npmPackageForVendor("pi")).toBeNull();
  });
});

describe("extractVersion / isOutdated", () => {
  it("pulls the first dotted version out of probe strings", () => {
    expect(extractVersion("pi 2.1.220")).toBe("2.1.220");
    expect(extractVersion("pi-rpc 0.144.1")).toBe("0.144.1");
    expect(extractVersion("0.2.112 (9bbd559) [stable]")).toBe("0.2.112");
    expect(extractVersion(null)).toBeNull();
  });

  it("flags strictly-newer latest as outdated", () => {
    expect(isOutdated("pi 2.1.200", "2.1.220")).toBe(true);
    expect(isOutdated("2.1.220", "2.1.220")).toBe(false);
    expect(isOutdated("2.1.220", "2.1.200")).toBe(false);
    expect(isOutdated(null, "1.0.0")).toBe(false);
  });
});

describe("fetchNpmLatest / fetchVendorLatests", () => {
  it("reads version from the npm registry JSON and caches it", async () => {
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ version: "2.1.220" }),
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    await expect(fetchNpmLatest("@example-tool/cli")).resolves.toBe("2.1.220");
    await expect(fetchNpmLatest("@example-tool/cli")).resolves.toBe("2.1.220");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  // Pi has no npm package, so the batch fetch never touches the registry:
  // the latest map stays empty and the Update CTA never fires.
  it("leaves the latest map empty for pi (no npm package to resolve)", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue({ ok: true, json: async () => ({ version: "9.9.9" }) });
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    const got = await fetchVendorLatests(["pi"]);
    expect(got).toEqual({});
    expect(fetchMock).not.toHaveBeenCalled();
  });
});
