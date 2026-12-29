import {
  test,
  expect,
  type Locator,
  type Page,
  type Route,
  type WebSocketRoute,
} from "@playwright/test";
import { readFileSync } from "node:fs";
import { describeView } from "../src/playlists.ts";
import { collectionFixture } from "./fixture-server.ts";

const exampleTracks = Array.from({ length: 12 }, (_, index) => ({
  title: `Example track ${index + 1}`,
  artists: ["Example artist"],
  yt_id: `audit${index}`,
  label: "Example label",
  release_date: "2026-11-01",
  bpm: 130,
  rating: 4,
}));
const errors = new WeakMap<Page, string[]>();
test.beforeEach(({ page }) => {
  errors.set(page, []);
  page.on("pageerror", (error) => errors.get(page)?.push(error.message));
});
test.afterEach(({ page }) => expect(errors.get(page)).toEqual([]));

async function openApp(
  page: Page,
  options: {
    empty?: boolean;
    noCollection?: boolean;
    holdRows?: boolean;
    /**
     * Downloaded audio, which the backend never sends (the default), serves as
     * `audioSeconds` of silence, fails to download, or doesn't offer at all.
     */
    audio?: "hold" | "ok" | "fail" | "off";
    audioSeconds?: number;
    /** What every search finds. */
    searchResults?: Record<string, unknown>[];
    /** Collection tracks like a search result, by the result's YouTube id. */
    similarTracks?: Record<string, Record<string, unknown>[]>;
    /** Leaves `validate-track` unanswered, for the test to answer itself. */
    holdValidation?: boolean;
    /** Shows the disco ball, hidden by default (in stored settings, unless there are some already). */
    discoBall?: boolean;
    /** How many tracks the collection has, more than a grid shows at once if need be. */
    trackCount?: number;
    /** Sends the repo's and collection's paths as a Windows backend does. */
    windowsPaths?: boolean;
    /** Further collections the repo has, by path, after the open one. */
    extraCollections?: string[];
    /** Leave set-collection for this path for the test to answer. */
    holdCollection?: string;
  } = {},
) {
  if (options.discoBall)
    await page.addInitScript(() => {
      if (localStorage.getItem("stereo_app_settings")) return;
      localStorage.setItem(
        "stereo_app_settings",
        JSON.stringify({
          appearance: "system",
          repoPath: "",
          collectionPath: "",
          backgroundVideo: true,
          shufflePlay: false,
          discoBall: { isShown: true },
        }),
      );
    });
  let socket: WebSocketRoute;
  const tracks = options.empty
    ? []
    : options.trackCount === undefined
      ? structuredClone(exampleTracks)
      : Array.from({ length: options.trackCount }, (_, index) => ({
          ...exampleTracks[0],
          title: `Example track ${index + 1}`,
          yt_id: `audit${index}`,
        }));
  const repoPath = options.windowsPaths
    ? "C:\\Users\\me\\.local\\share\\stereo\\gitrepos\\audit"
    : "/audit";
  const collection = {
    path: `${repoPath}${options.windowsPaths ? "\\" : "/"}collection.db`,
    size: tracks.length,
  };
  const messages: Record<string, unknown>[] = [];
  /** Ids the collection answers `get-collection-track` as not containing. */
  const absent = new Set<string>();
  await page.route("https://www.youtube.com/**", (route) => route.abort());
  await page.route("https://i.ytimg.com/**", (route) => route.abort());
  const audioRequests: string[] = [];
  /** Requests answered with `hold`, which a test may still answer itself. */
  const heldAudio: Route[] = [];
  /** Replies to the queue's `get-rows` (the whole view), while held. */
  let holdQueue = false;
  const heldQueue: (() => void)[] = [];
  let audio = options.audio ?? "hold";
  if (audio !== "off")
    await page.route("**/audio/**", (route) => {
      const url = new URL(route.request().url());
      audioRequests.push(
        `${route.request().method()} ${url.pathname}?${url.searchParams}`,
      );
      if (audio === "hold") return void heldAudio.push(route);
      if (audio === "fail")
        return route.fulfill({ status: 502, body: "yt-dlp failed" });
      // Range requests as the backend serves them; Chromium only seeks with those.
      const wav = silentWav(options.audioSeconds ?? 1);
      const range = /bytes=(\d+)-(\d*)/.exec(
        route.request().headers()["range"] ?? "",
      );
      if (!range)
        return route.fulfill({
          status: 200,
          contentType: "audio/wav",
          headers: { "accept-ranges": "bytes" },
          body: wav,
        });
      const start = Number(range[1]);
      const end = range[2] ? Number(range[2]) : wav.length - 1;
      return route.fulfill({
        status: 206,
        contentType: "audio/wav",
        headers: {
          "accept-ranges": "bytes",
          "content-range": `bytes ${start}-${end}/${wav.length}`,
        },
        body: wav.subarray(start, end + 1),
      });
    });
  let pairingCodes = 0;
  await page.routeWebSocket("**/ws", (ws) => {
    socket = ws;
    const send = (message: unknown) => ws.send(JSON.stringify(message));
    ws.onMessage((raw) => {
      const message = JSON.parse(raw.toString());
      messages.push(message);
      switch (message.type) {
        case "get-rows": {
          const reply = () =>
            send({
              type: "rows",
              id: message.id,
              rows:
                message.filterModel && Object.keys(message.filterModel).length
                  ? []
                  : tracks.slice(
                      message.startRow ?? 0,
                      message.endRow ?? tracks.length,
                    ),
              last_row:
                message.filterModel && Object.keys(message.filterModel).length
                  ? 0
                  : tracks.length,
            });
          if (options.holdRows) break;
          if (holdQueue && message.endRow === 10000) heldQueue.push(reply);
          else reply();
          break;
        }
        case "set-repo":
          if (message.path !== repoPath) break;
          send({
            type: "collections",
            collections: options.noCollection
              ? []
              : [
                  collection,
                  ...(options.extraCollections ?? []).map((path) => ({
                    path,
                    size: 0,
                  })),
                ],
          });
          break;
        case "set-collection":
          if (message.path === options.holdCollection) break;
          send({
            type: "collection-info",
            id: message.id,
            collection: { ...collection, path: message.path },
          });
          break;
        case "get-track-info": {
          const track = tracks.find((track) => track.yt_id === message.yt_id);
          if (track) send({ type: "track-info", track });
          break;
        }
        case "get-spotify-session":
          send({ type: "spotify-session", id: message.id, connected: true });
          break;
        case "create-pairing-code":
          pairingCodes += 1;
          if (pairingCodes > 16) {
            send({
              type: "error-reply",
              id: message.id,
              message:
                "too many pending pairing codes; try again in a few minutes",
            });
            break;
          }
          send({
            type: "pairing-code",
            id: message.id,
            code: `ABCDEFGH${String(pairingCodes).padStart(2, "0")}`,
            expires_in: 120,
          });
          break;
        case "get-youtube-session":
          send({
            type: "youtube-session",
            id: message.id,
            browser: null,
            account: null,
          });
          break;
        case "connect-youtube-session":
          send(
            message.login
              ? {
                  type: "youtube-session",
                  id: message.id,
                  browser: "Firefox (work)",
                  account: "Work Channel (@work)",
                }
              : {
                  type: "youtube-logins",
                  id: message.id,
                  logins: [
                    {
                      id: "/p/personal/cookies.sqlite",
                      browser: "Firefox (personal)",
                      account: "Me (@me)",
                    },
                    {
                      id: "/p/work/cookies.sqlite",
                      browser: "Firefox (work)",
                      account: "Work Channel (@work)",
                    },
                  ],
                },
          );
          break;
        case "search":
          // Streamed one at a time, as the backend does, with the result's fields beside
          // its track.
          send([
            ...(options.searchResults ?? []).map(
              ({ source, chart_position, version_unconfirmed, ...track }) => ({
                type: "search-result",
                query_id: message.query_id,
                track,
                source: source ?? "beatport",
                chart_position,
                version_unconfirmed,
              }),
            ),
            { type: "search-complete", query_id: message.query_id },
          ]);
          break;
        case "search-youtube-videos": {
          // A pasted link gives just that video; searches find nothing.
          const linked = /[?&]v=([\w-]{11})/.exec(message.query)?.[1];
          send({
            type: "youtube-videos",
            id: message.id,
            videos: linked
              ? [
                  {
                    id: linked,
                    title: `Video ${linked}`,
                    channel: "Example channel",
                    duration_secs: 300,
                  },
                ]
              : [],
          });
          break;
        }
        case "validate-track":
          if (options.holdValidation) break;
          send({
            type: "validate-track-reply",
            id: message.id,
            is_valid: !!message.track.title.trim(),
          });
          break;
        case "update-rating": {
          const track = tracks.find((track) => track.yt_id === message.yt_id);
          if (track) track.rating = message.rating;
          break;
        }
        case "update-bpm": {
          const track = tracks.find((track) => track.yt_id === message.yt_id);
          if (track) {
            track.bpm = message.bpm;
            send({ type: "track-update", track });
          }
          break;
        }
        case "get-collection-track":
          send({
            type: "collection-track",
            id: message.id,
            track:
              (message.collection === collection.path &&
                !absent.has(message.yt_id) &&
                tracks.find((track) => track.yt_id === message.yt_id)) ||
              null,
          });
          break;
        case "find-similar-tracks":
          send({
            type: "similar-tracks",
            id: message.id,
            similar:
              message.collection === collection.path
                ? message.tracks.map(
                    (t: { yt_id: string }) =>
                      options.similarTracks?.[t.yt_id] ?? [],
                  )
                : [],
          });
          break;
        case "collection-contains-ids":
          send({
            type: "collection-contains-ids-response",
            id: message.id,
            contained: message.yt_ids.filter((id: string) =>
              tracks.some((track) => track.yt_id === id),
            ),
          });
          break;
      }
    });
    setTimeout(
      () =>
        send([
          {
            type: "backend-info",
            version: "test",
            home_dir: "/audit",
            audio_key: audio === "off" ? null : "test-key",
          },
          { type: "repos", repos: [{ path: repoPath, remote: null }] },
        ]),
      20,
    );
  });
  await page.goto("/");
  await expect(
    page.locator(".collection-controls").getByRole("button").first(),
  ).toBeVisible();
  await expect(
    page.getByText("Connecting to Stereo…", { exact: true }),
  ).toHaveCount(0);
  return {
    messages,
    tracks,
    collection,
    absent,
    audioRequests,
    heldAudio,
    /** Holds the replies that set the queue to the collection's view, or sends them. */
    holdQueue: (hold: boolean) => {
      holdQueue = hold;
      if (!hold) heldQueue.splice(0).forEach((reply) => reply());
    },
    /** Changes how further audio requests are answered (not "off"). */
    setAudio: (mode: "hold" | "ok" | "fail") => {
      audio = mode;
    },
    get socket() {
      return socket;
    },
    send: (message: unknown) => socket.send(JSON.stringify(message)),
    disconnect: () => socket.close(),
  };
}

/**
 * A notification's text in the toast stack. Astryx also announces it in a live
 * region, so it's on the page twice.
 */
function toastText(
  page: Page,
  text: string | RegExp,
  options?: { exact?: boolean },
) {
  return page
    .getByRole("region", { name: "Notifications" })
    .getByText(text, options);
}

/**
 * The keydown of an Enter that commits an input method editor's text, which
 * mustn't submit a dialog's form.
 */
const composingEnter = {
  key: "Enter",
  code: "Enter",
  isComposing: true,
  bubbles: true,
  cancelable: true,
};

/**
 * Plays the collection's first track, which loading the page only selects.
 */
async function startPlayback(page: Page) {
  await expect(page.locator('.ag-row[row-index="0"]')).toBeVisible();
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Play");
  await button.click();
}

/** A mono 8 kHz WAV file of silence. */
function silentWav(seconds: number): Buffer {
  const rate = 8000;
  const dataSize = rate * seconds * 2;
  const wav = Buffer.alloc(44 + dataSize);
  wav.write("RIFF", 0);
  wav.writeUInt32LE(36 + dataSize, 4);
  wav.write("WAVEfmt ", 8);
  wav.writeUInt32LE(16, 16);
  wav.writeUInt16LE(1, 20);
  wav.writeUInt16LE(1, 22);
  wav.writeUInt32LE(rate, 24);
  wav.writeUInt32LE(rate * 2, 28);
  wav.writeUInt16LE(2, 32);
  wav.writeUInt16LE(16, 34);
  wav.write("data", 36);
  wav.writeUInt32LE(dataSize, 40);
  return wav;
}

test("focused controls retain Space; global shortcuts work on the page", async ({
  page,
}) => {
  await openApp(page);
  const shuffle = page.getByRole("button", {
    name: "Toggle shuffle play",
    exact: true,
  });
  await shuffle.focus();
  await page.keyboard.press("Space");
  await expect(shuffle).toHaveAttribute("aria-pressed", "true");
  await page.locator("body").click({ position: { x: 1, y: 1 } });
  await page.keyboard.press("s");
  await expect(shuffle).toHaveAttribute("aria-pressed", "false");
  await page.getByRole("button", { name: /^Spotify:/ }).click();
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Cancel", exact: true })
    .focus();
  await page.keyboard.press("Space");
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

test("Space selects the focused row and Shift+Space a range", async ({
  page,
}) => {
  await openApp(page);
  const cell = page.locator('.ag-row[row-index="1"] [col-id="title"]');
  const selected = () =>
    page
      .locator(".ag-row-selected")
      .evaluateAll((rows) => rows.map((r) => r.getAttribute("row-index")));
  await cell.click();
  expect(await selected()).toEqual([]);
  await page.keyboard.press("Space");
  await expect.poll(selected).toEqual(["1"]);
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Shift+Space");
  await expect.poll(selected).toEqual(["1", "2", "3"]);
  await page.keyboard.press("Space");
  await expect.poll(selected).toEqual(["1", "2"]);
  // On the checkbox's own cell, once.
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("Space");
  await expect.poll(selected).toEqual(["1", "2", "3"]);
  // The selection didn't also start playback.
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName("Play");
});

test("Space selects a row whose checkbox is scrolled out of view", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openApp(page);
  await page.locator('.ag-row[row-index="1"] [col-id="title"]').click();
  await page.keyboard.press("ControlOrMeta+ArrowRight");
  await expect(
    page.locator('.ag-row[row-index="1"] .ag-selection-checkbox'),
  ).toHaveCount(0);
  await page.keyboard.press("Space");
  await expect(page.locator('.ag-row[row-index="1"]')).toHaveClass(
    /ag-row-selected/,
  );
});

test("a clicked grid cell is outlined only for keyboard navigation", async ({
  page,
}) => {
  await openApp(page);
  const outline = () =>
    page
      .locator(".ag-cell-focus")
      .evaluate((e) => getComputedStyle(e, "::before").borderTopColor);
  await page.locator('.ag-row[row-index="1"] [col-id="title"]').click();
  expect(await outline()).toBe("rgba(0, 0, 0, 0)");
  await page.keyboard.press("ArrowDown");
  await expect.poll(outline).not.toBe("rgba(0, 0, 0, 0)");
});

test("the BPM column's name fits beside its filter button", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1900, height: 844 });
  await openApp(page);
  const name = page.locator(
    '.ag-header-cell[col-id="bpm"] .ag-header-cell-text',
  );
  await expect(name).toHaveText("BPM");
  expect(
    await name.evaluate((e) => e.scrollWidth - e.clientWidth),
  ).toBeLessThanOrEqual(0);
});

test("rating changes on click and has an explicit clear action", async ({
  page,
}) => {
  const { messages } = await openApp(page);
  const row = page.locator('.ag-row[row-index="0"]');
  const group = row.getByRole("group", { name: "Rating for Example track 1" });
  await expect(
    group.getByRole("button", { name: "4 of 5 stars" }),
  ).toHaveAttribute("aria-pressed", "true");
  await group.getByRole("button", { name: "5 of 5 stars" }).click();
  await expect(
    group.getByRole("button", { name: "5 of 5 stars" }),
  ).toHaveAttribute("aria-pressed", "true");
  expect(
    messages.some(
      (message) => message.type === "update-rating" && message.rating === 5,
    ),
  ).toBe(true);
  await row.getByRole("button", { name: "Clear rating" }).click();
  await expect
    .poll(() =>
      messages.some(
        (message) =>
          message.type === "update-rating" && message.rating === null,
      ),
    )
    .toBe(true);
});

test("an artist credited twice leaves nothing behind when the row changes", async ({
  page,
}) => {
  const { tracks } = await openApp(page);
  const row = page.locator('.ag-row[row-index="0"]');
  const artists = row.locator('[col-id="artists"]');
  // A rating refreshes the grid's rows from the collection.
  const refresh = (stars: number) =>
    row
      .getByRole("group", { name: "Rating for Example track 1" })
      .getByRole("button", { name: `${stars} of 5 stars` })
      .click();
  tracks[0].artists = ["Myd", "Chambord", "Chambord"];
  await refresh(5);
  await expect(artists).toHaveText("Myd·Chambord·Chambord");
  tracks[0].artists = ["LUCH", "Ape Drums"];
  await refresh(3);
  await expect(artists).toHaveText("LUCH·Ape Drums");
});

test("notifications stack and a later notification gets its full lifetime", async ({
  page,
}) => {
  const { send } = await openApp(page);
  send([
    { type: "notification", kind: "error", message: "First warning" },
    { type: "notification", kind: "error", message: "Second warning" },
  ]);
  await expect(toastText(page, "First warning")).toBeVisible();
  await expect(toastText(page, "Second warning")).toBeVisible();
  send({ type: "notification", kind: "info", message: "First information" });
  await expect(toastText(page, "First information")).toBeVisible();
  await page.waitForTimeout(4200);
  send({ type: "notification", kind: "info", message: "Later information" });
  await page.waitForTimeout(1200);
  await expect(toastText(page, "Later information")).toBeVisible();
});

for (const width of [390, 768, 1440]) {
  test(`header and playback stay usable at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 844 });
    await openApp(page);
    await expect(page.getByRole("main")).toHaveCount(1);
    const expectOnScreen = async (control: Locator) => {
      await expect(control).toBeInViewport();
      const box = await control.boundingBox();
      expect(box!.x).toBeGreaterThanOrEqual(0);
      expect(box!.x + box!.width).toBeLessThanOrEqual(width);
    };
    for (const control of [
      page.locator(".collection-controls").getByRole("button").first(),
      page.getByRole("button", { name: /^YouTube:/ }),
      page.getByRole("button", { name: /^Spotify:/ }),
      page.getByRole("button", { name: /^Beatport:/ }),
      page.getByRole("button", { name: "Health check", exact: true }),
      page.getByRole("button", { name: "Search", exact: true }),
      page.getByRole("button", { name: "Toggle shuffle play", exact: true }),
    ]) {
      await expectOnScreen(control);
    }
    const grid = await page.locator(".grid").boundingBox();
    expect(grid!.height).toBeGreaterThan(300);
    // Up to 48rem the appearance switch moves from the nav bar into Settings.
    const appearance = page.getByRole("radiogroup", { name: "Appearance" });
    if (width <= 768) {
      await expect(appearance).toHaveCount(0);
      await page.getByRole("button", { name: "Settings", exact: true }).click();
    }
    await expectOnScreen(appearance);
    const dark = appearance.getByRole("radio", { name: "Dark" });
    await dark.click();
    await expect(dark).toBeChecked();
  });
}

for (const width of [390, 1440]) {
  test(`health check keeps a diagnostic report and supports reruns at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 844 });
    const { messages, send } = await openApp(page, { noCollection: true });
    const requests = () =>
      messages.filter((message) => message.type === "run-health-check");
    const trigger = page.getByRole("button", {
      name: "Health check",
      exact: true,
    });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Health check" });
    await expect(dialog).toBeVisible();
    await expect(
      dialog.getByRole("progressbar", { name: "Checking search services…" }),
    ).toBeVisible();
    await expect.poll(() => requests().length).toBe(1);
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(trigger).toBeFocused();
    await trigger.click();
    expect(requests()).toHaveLength(1);
    const checks = [
      "Beatport",
      "SoundCloud",
      "Volumo",
      "Traxsource",
      "Spotify",
      "YouTube",
      "Shazam",
      "Beatport charts",
      "Traxsource charts",
    ].map((name, index) => ({
      name,
      probe: "Search for “Solomun”",
      status: index === 0 ? "failed" : "passed",
      message:
        index === 0
          ? "request blocked by Cloudflare's bot check (HTTP 403). Reconnect Beatport to refresh the browser clearance."
          : "3 usable results; e.g. Solomun – Example track",
      duration_ms: 1234,
    }));
    send({
      type: "health-check",
      id: requests()[0].id,
      checked_at: "2026-11-13T12:00:00Z",
      checks,
    });
    await expect(dialog.getByText("1 of 9 checks failed.")).toBeVisible();
    await expect(dialog.getByText(checks[0].message)).toBeVisible();
    await expect(dialog.getByRole("listitem")).toHaveCount(9);
    const box = await dialog.boundingBox();
    expect(box!.x).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width).toBeLessThanOrEqual(width);
    const copy = dialog.getByRole("button", {
      name: "Copy report",
      exact: true,
    });
    await copy.scrollIntoViewIfNeeded();
    await page.evaluate(() => {
      Object.defineProperty(navigator.clipboard, "writeText", {
        configurable: true,
        value: async (text: string) => {
          document.documentElement.dataset.copiedReport = text;
        },
      });
    });
    await copy.click();
    await expect(
      dialog.getByRole("button", { name: "Copied", exact: true }),
    ).toBeVisible();
    expect(
      await page.locator("html").getAttribute("data-copied-report"),
    ).toContain("FAILED Beatport (1234 ms)");
    await dialog.getByRole("button", { name: "Close", exact: true }).click();
    await trigger.click();
    await expect(dialog.getByText("1 of 9 checks failed.")).toBeVisible();
    expect(requests()).toHaveLength(1);
    await dialog
      .getByRole("button", { name: "Run again", exact: true })
      .click();
    await expect.poll(() => requests().length).toBe(2);
    send({
      type: "health-check",
      id: requests()[1].id,
      checked_at: "2026-11-13T12:01:00Z",
      checks: checks.map((check) => ({ ...check, status: "passed" })),
    });
    await expect(dialog.getByText("All 9 checks passed.")).toBeVisible();
  });
}

test("a connection that comes straight back reselects its repo without a toast", async ({
  page,
}) => {
  const { messages, disconnect } = await openApp(page);
  const count = (type: string) =>
    messages.filter((message) => message.type === type).length;
  await expect.poll(() => count("set-collection")).toBe(1);
  // Notes a connection toast appearing at any point, even one dismissed on reconnecting.
  await page.evaluate(() => {
    const observer = new MutationObserver(() => {
      if (document.body.textContent?.includes("Lost the connection"))
        Object.assign(window, { sawConnectionToast: true });
    });
    observer.observe(document.body, {
      childList: true,
      subtree: true,
      characterData: true,
    });
  });
  disconnect();
  // Retried at once, not after the usual pause.
  await expect.poll(() => count("set-collection"), { timeout: 2500 }).toBe(2);
  // Past the toast's grace period.
  await page.waitForTimeout(2500);
  expect(
    await page.evaluate(
      () => (window as { sawConnectionToast?: boolean }).sawConnectionToast,
    ),
  ).toBeUndefined();
});

const playlistDueForSync = {
  id: "p1",
  name: "Warmup",
  collection: "/audit/collection.db",
  filter_model: {},
  sort_model: [],
  limit: null,
  spotify: { playlist_id: "sp1", auto_sync: true },
  youtube: null,
  updated_at: 1,
  spotify_status: null,
  youtube_status: null,
};

for (const withError of [false, true]) {
  test(`a page woken with a dead connection${withError ? " and an error" : ""} syncs playlists only once the repo is reselected`, async ({
    page,
  }) => {
    // Wrapped after the mock (`routeWebSocket`) has replaced the class.
    await page.addInitScript(() => {
      setTimeout(() => {
        window.WebSocket = class extends window.WebSocket {
          constructor(url: string | URL, protocols?: string | string[]) {
            super(url, protocols);
            if (new URL(url).pathname === "/ws")
              Object.assign(window, { lastSocket: this });
          }
        };
      });
    });
    const app = await openApp(page);
    const { messages, send } = app;
    send({ type: "playlists", playlists: [playlistDueForSync] });
    await expect
      .poll(() => messages.some((m) => m.type === "sync-playlist"))
      .toBe(true);
    // The playlists' arrival and the auto-sync check can each send one.
    await page.waitForTimeout(500);
    const before = messages.length;
    // Resuming can open a new socket before the old one reports its close.
    const oldSocket = app.socket;
    // A phone unlocked after its connection died: the page comes back before it hears so.
    await page.evaluate((withError) => {
      const socket = (window as unknown as { lastSocket: WebSocket })
        .lastSocket;
      // Closed, before the close event: as Safari sees a connection that died while locked.
      Object.defineProperty(socket, "readyState", {
        configurable: true,
        get: () => WebSocket.CLOSED,
      });
      document.dispatchEvent(new Event("visibilitychange"));
      // A failed connection's error event comes before its close event.
      if (withError) socket.onerror?.(new Event("error"));
      delete (socket as { readyState?: number }).readyState;
    }, withError);
    await oldSocket.close();
    const since = () => messages.slice(before).map((m) => m.type);
    // Retried at once, also after an error.
    await expect
      .poll(() => since().includes("set-repo"), { timeout: 1500 })
      .toBe(true);
    // The reselected repo's playlists, still due for a sync.
    send({ type: "playlists", playlists: [playlistDueForSync] });
    await expect.poll(() => since().includes("sync-playlist")).toBe(true);
    // As the server forgets the repo with the connection, a sync before `set-repo` fails.
    expect(since().indexOf("sync-playlist")).toBeGreaterThan(
      since().indexOf("set-repo"),
    );
  });
}

test("a change sent to a connection that already died is reported as not saved", async ({
  page,
}) => {
  // Wrapped after the mock (`routeWebSocket`) has replaced the class.
  await page.addInitScript(() => {
    setTimeout(() => {
      window.WebSocket = class extends window.WebSocket {
        constructor(url: string | URL, protocols?: string | string[]) {
          super(url, protocols);
          if (new URL(url).pathname === "/ws")
            Object.assign(window, { lastSocket: this });
        }
      };
    });
  });
  const { messages, disconnect } = await openApp(page);
  const group = page
    .locator('.ag-row[row-index="0"]')
    .getByRole("group", { name: "Rating for Example track 1" });
  await expect(group).toBeVisible();
  // Closed, before the close event: the rating waits for a connection that is gone.
  await page.evaluate(() => {
    const socket = (window as unknown as { lastSocket: WebSocket }).lastSocket;
    Object.defineProperty(socket, "readyState", {
      configurable: true,
      get: () => WebSocket.CLOSED,
    });
  });
  await group.getByRole("button", { name: "5 of 5 stars" }).click();
  await page.evaluate(() => {
    const socket = (window as unknown as { lastSocket: WebSocket }).lastSocket;
    delete (socket as { readyState?: number }).readyState;
  });
  disconnect();
  await expect(
    toastText(page, /that change wasn't saved/).first(),
  ).toBeVisible();
  await expect
    .poll(() => messages.filter((m) => m.type === "set-collection").length)
    .toBe(2);
  expect(
    messages.some((m) => m.type === "update-rating" && m.rating === 5),
  ).toBe(false);
});

test("a page woken with a connection that died unnoticed checks it and resumes its repo", async ({
  page,
}) => {
  const { messages } = await openApp(page);
  await expect
    .poll(() => messages.some((m) => m.type === "set-collection"))
    .toBe(true);
  const before = messages.length;
  // Hidden long enough to be checked on return. The mock never answers a heartbeat, as a dead
  // connection wouldn't.
  await page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "hidden",
    });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.waitForTimeout(2200);
  await page.evaluate(() => {
    delete (document as { visibilityState?: string }).visibilityState;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await expect
    .poll(() => messages.slice(before).find((m) => m.type === "set-repo"), {
      timeout: 6000,
    })
    .toMatchObject({ resume: true });
  expect(messages.slice(before).some((m) => m.type === "heartbeat")).toBe(true);
});

test("health check recovers from a lost connection", async ({ page }) => {
  const { messages, send, disconnect } = await openApp(page);
  await page.getByRole("button", { name: "Health check", exact: true }).click();
  await expect
    .poll(() => messages.some((message) => message.type === "run-health-check"))
    .toBe(true);
  disconnect();
  const dialog = page.getByRole("dialog", { name: "Health check" });
  await expect(
    dialog.getByText(
      "Connection lost during the health check. Reconnect and try again.",
    ),
  ).toBeVisible();
  await expect(
    dialog.getByRole("button", { name: "Run checks", exact: true }),
  ).toBeEnabled();
  await dialog.getByRole("button", { name: "Run checks", exact: true }).click();
  await expect
    .poll(
      () =>
        messages.filter((message) => message.type === "run-health-check")
          .length,
    )
    .toBe(2);
  const request = messages.filter(
    (message) => message.type === "run-health-check",
  )[1];
  send({
    type: "health-check",
    id: request.id,
    checked_at: "2026-11-13T12:00:00Z",
    checks: [
      {
        name: "YouTube",
        probe: "Search for “Daft Punk One More Time”",
        status: "passed",
        message: "3 usable results; e.g. Daft Punk - One More Time",
        duration_ms: 800,
      },
    ],
  });
  await expect(dialog.getByText("All 1 checks passed.")).toBeVisible();
  await expect(
    dialog.getByText(
      "Connection lost during the health check. Reconnect and try again.",
    ),
  ).toHaveCount(0);
});

test("column customizations survive crossing the compact breakpoint", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 844 });
  await openApp(page);
  const header = (colId: string) =>
    page.locator(`.ag-header-cell[col-id="${colId}"]`);
  const resize = async (colId: string, by: number) => {
    const handle = header(colId).locator(".ag-header-cell-resize");
    const box = (await handle.boundingBox())!;
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + box.width / 2, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2 + by, y, { steps: 5 });
    await page.mouse.up();
  };
  const widthOf = async (colId: string) =>
    Math.round((await header(colId).boundingBox())!.width);

  // The grid state the app saves (and restores on reload): off-screen columns aren't
  // rendered, so their widths and visibility are read from there.
  const saved = async () => {
    const state = await page.evaluate(() =>
      JSON.parse(localStorage.getItem("stereo_app_grid_state_v2") ?? "{}"),
    );
    const sizing = (colId: string) =>
      state.columnSizing?.columnSizingModel?.find(
        (s: { colId: string }) => s.colId === colId,
      );
    return {
      title: sizing("title"),
      plays: sizing("play_count"),
      hidden: state.columnVisibility?.hiddenColIds ?? [],
    };
  };

  // Plays first: a wider Title pushes it off-screen.
  await resize("play_count", 70);
  await resize("title", 100);
  await page.getByRole("button", { name: "Columns", exact: true }).click();
  await page.getByRole("menuitemcheckbox", { name: "Spotify ID" }).click();
  await page.keyboard.press("Escape");
  await expect.poll(async () => (await saved()).hidden).not.toContain("sp_id");
  // The grid scrolls sideways at this width, so Title keeps the width it was dragged to.
  const before = await saved();
  expect(before.title.flex).toBeUndefined();
  expect(before.title.width).toBeGreaterThan(200);
  expect(before.plays.width).toBe(160);

  for (const width of [390, 1440]) {
    await page.setViewportSize({ width, height: 844 });
    // The compact layout narrows the controls column...
    await expect
      .poll(async () => widthOf("yt_id"))
      .toBe(width === 390 ? 120 : 136);
    // ...and leaves the user's settings alone.
    expect(await saved()).toEqual(before);
  }
});

// The right edge of the last column and of the grid's header row.
const gridColumnsEnd = (page: Page) =>
  page.evaluate(() => {
    const viewport = document.querySelector(".grid .ag-header-row-column");
    const cells = [
      ...document.querySelectorAll(".grid .ag-header-cell[col-id]"),
    ].map((c) => c.getBoundingClientRect().right);
    if (!viewport || !cells.length) return { columns: 0, grid: Infinity };
    return {
      columns: Math.max(...cells),
      grid: viewport.getBoundingClientRect().right,
    };
  });

test("resized free-text columns keep filling a wider grid", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 844 });
  await openApp(page);
  const header = (colId: string) =>
    page.locator(`.ag-header-cell[col-id="${colId}"]`);
  const widthOf = async (colId: string) =>
    (await header(colId).boundingBox())!.width;
  const drag = async (colId: string, by: number) => {
    const handle = header(colId).locator(".ag-header-cell-resize");
    const box = (await handle.boundingBox())!;
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + box.width / 2, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2 + by, y, { steps: 5 });
    await page.mouse.up();
  };

  // Resizing Label, the last free-text column, used to fix all three widths.
  await drag("label", 60);
  await drag("artists", -40);
  await expect
    .poll(async () => {
      const { columns, grid } = await gridColumnsEnd(page);
      return Math.abs(grid - columns);
    })
    .toBeLessThan(2);
  const plays = await widthOf("play_count");
  const before = {
    title: await widthOf("title"),
    artist: await widthOf("artists"),
    label: await widthOf("label"),
  };

  await page.setViewportSize({ width: 2200, height: 844 });
  await expect
    .poll(async () => widthOf("title"))
    .toBeGreaterThan(before.title + 50);
  const { columns, grid } = await gridColumnsEnd(page);
  expect(Math.abs(grid - columns)).toBeLessThan(2);
  const after = {
    title: await widthOf("title"),
    artist: await widthOf("artists"),
    label: await widthOf("label"),
  };
  // The free-text columns took the extra 600px in proportion...
  const grown = after.title / before.title;
  expect(after.artist / before.artist).toBeCloseTo(grown, 1);
  expect(after.label / before.label).toBeCloseTo(grown, 1);
  expect(after.title + after.artist + after.label).toBeCloseTo(
    before.title + before.artist + before.label + 600,
    -1,
  );
  // ...and Plays kept its width.
  expect(await widthOf("play_count")).toBe(plays);
});

test("a saved state with fixed free-text widths loads filling the grid", async ({
  page,
}) => {
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_grid_state_v2")) return;
    localStorage.setItem(
      "stereo_app_grid_state_v2",
      JSON.stringify({
        columnSizing: {
          columnSizingModel: [
            { colId: "title", width: 300 },
            { colId: "artists", width: 200 },
            { colId: "label", width: 150 },
            { colId: "play_count", width: 140 },
          ],
        },
        columnVisibility: { hiddenColIds: ["bp_id", "sp_id", "mb_id"] },
      }),
    );
  });
  await page.setViewportSize({ width: 1920, height: 844 });
  await openApp(page);
  const widthOf = async (colId: string) =>
    (await page.locator(`.ag-header-cell[col-id="${colId}"]`).boundingBox())!
      .width;

  await expect
    .poll(async () => {
      const { columns, grid } = await gridColumnsEnd(page);
      return Math.abs(grid - columns);
    })
    .toBeLessThan(2);
  const title = await widthOf("title");
  expect(title).toBeGreaterThan(300);
  expect((await widthOf("artists")) / title).toBeCloseTo(2 / 3, 1);
  expect((await widthOf("label")) / title).toBeCloseTo(1 / 2, 1);
  expect(await widthOf("play_count")).toBe(140);
});

// Helpers for the free-text column tests below.
const columnHelpers = (page: Page) => {
  const header = (colId: string) =>
    page.locator(`.ag-header-cell[col-id="${colId}"]`);
  const widthOf = async (colId: string) =>
    (await header(colId).boundingBox())!.width;
  const drag = async (colId: string, by: number) => {
    const handle = header(colId).locator(".ag-header-cell-resize");
    const box = (await handle.boundingBox())!;
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + box.width / 2, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2 + by, y, { steps: 5 });
    await page.mouse.up();
  };
  const savedFlex = async () => {
    const state = await page.evaluate(() =>
      JSON.parse(localStorage.getItem("stereo_app_grid_state_v2") ?? "{}"),
    );
    const sizing = (colId: string) =>
      state.columnSizing?.columnSizingModel?.find(
        (s: { colId: string }) => s.colId === colId,
      );
    return {
      flex: ["title", "artists", "label"].map(
        (colId): number | undefined => sizing(colId)?.flex,
      ),
      plays: sizing("play_count")?.width as number | undefined,
    };
  };
  const fills = () =>
    expect
      .poll(async () => {
        const { columns, grid } = await gridColumnsEnd(page);
        return Math.abs(grid - columns);
      })
      .toBeLessThan(2);
  return { header, widthOf, drag, savedFlex, fills };
};

test("dragging a fixed column of a cramped grid keeps the free-text proportions", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 844 });
  await openApp(page);
  const { header, widthOf, drag, savedFlex, fills } = columnHelpers(page);
  await drag("title", 100);
  await expect
    .poll(async () => {
      const [title, artists] = (await savedFlex()).flex;
      return (title ?? 0) - (artists ?? 0);
    })
    .toBeGreaterThan(50);
  const weights = (await savedFlex()).flex;
  const widths = async () =>
    Promise.all(["title", "artists", "label"].map(widthOf));
  const before = await widths();

  // At the free-text columns' minimum widths, widen Plays.
  await page.setViewportSize({ width: 390, height: 844 });
  await expect.poll(async () => widthOf("title")).toBe(100);
  // Again if the grid was still laying out its columns, which undoes the scroll.
  await expect(async () => {
    await page
      .locator(".grid .ag-body-horizontal-scroll-viewport")
      .evaluate((e) => (e.scrollLeft = e.scrollWidth));
    await expect(header("play_count")).toBeInViewport({ timeout: 500 });
  }).toPass();
  const plays = await widthOf("play_count");
  await drag("play_count", 45);
  await expect.poll(async () => (await savedFlex()).plays).toBe(plays + 45);

  // With room again, the free-text columns have their proportions from before.
  await page.setViewportSize({ width: 1600, height: 844 });
  await expect(header("title")).toBeVisible();
  await fills();
  await expect.poll(async () => (await savedFlex()).flex).toEqual(weights);
  // Title is still the widest (Plays' 45px come out of it, the others being at their
  // minimums).
  const after = await widths();
  expect(after[0] - after[1]).toBeGreaterThan(before[0] - before[1] - 50);
  expect(after[0] - after[1]).toBeGreaterThan(50);
});

test("a free-text column dragged wider in a cramped grid keeps its width", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openApp(page);
  const { widthOf, drag, fills } = columnHelpers(page);
  await expect.poll(async () => widthOf("title")).toBe(100);
  await drag("title", 55);
  await expect.poll(async () => widthOf("title")).toBe(155);
  // Still after the drag has settled.
  await page.waitForTimeout(200);
  expect(await widthOf("title")).toBe(155);
  expect(await widthOf("artists")).toBe(100);

  // Title's weight is its 155px, Artist's and Label's their default 3:2 on the scale
  // their 100px gave them (Artist 120, Label 80).
  await page.setViewportSize({ width: 1600, height: 844 });
  await expect.poll(async () => widthOf("title")).toBeGreaterThan(155);
  await fills();
  const title = await widthOf("title");
  expect((await widthOf("artists")) / title).toBeCloseTo(120 / 155, 1);
  expect((await widthOf("label")) / title).toBeCloseTo(80 / 155, 1);
});

test("a free-text column dragged wider in a cramped grid keeps its width after a reload", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 844 });
  await openApp(page);
  const { widthOf, drag, fills } = columnHelpers(page);
  await expect.poll(async () => widthOf("title")).toBe(120);
  await drag("title", 80);
  await expect.poll(async () => widthOf("title")).toBe(200);
  await expect
    .poll(async () => {
      const state = await page.evaluate(() =>
        JSON.parse(localStorage.getItem("stereo_app_grid_state_v2") ?? "{}"),
      );
      return state.columnSizing?.columnSizingModel?.find(
        (s: { colId: string }) => s.colId === "title",
      )?.width;
    })
    .toBe(200);

  await page.reload();
  await expect.poll(async () => widthOf("title")).toBe(200);
  expect(await widthOf("artists")).toBe(120);

  // With room, the three fill the grid in proportions that keep Title wider.
  await page.setViewportSize({ width: 2000, height: 844 });
  await expect.poll(async () => widthOf("title")).toBeGreaterThan(250);
  await fills();
  // Artist and Label keep their default proportions (3:2).
  expect((await widthOf("label")) / (await widthOf("artists"))).toBeCloseTo(
    2 / 3,
    1,
  );
});

test("resetting the columns drops a cramped drag's proportions", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openApp(page);
  const { widthOf, drag, fills } = columnHelpers(page);
  await expect.poll(async () => widthOf("title")).toBe(100);
  await drag("title", 55);
  await expect.poll(async () => widthOf("title")).toBe(155);
  await page.getByRole("button", { name: "Columns", exact: true }).click();
  await page.getByRole("menuitem", { name: "Reset columns" }).click();
  await page.keyboard.press("Escape");
  await expect.poll(async () => widthOf("title")).toBe(100);

  // The default proportions (3:3:2), not the drag's.
  await page.setViewportSize({ width: 1600, height: 844 });
  await fills();
  const title = await widthOf("title");
  expect((await widthOf("artists")) / title).toBeCloseTo(1, 1);
  expect((await widthOf("label")) / title).toBeCloseTo(2 / 3, 1);
});

test("free-text columns a saved state lacks get their default flex", async ({
  page,
}) => {
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_grid_state_v2")) return;
    localStorage.setItem(
      "stereo_app_grid_state_v2",
      JSON.stringify({
        columnSizing: { columnSizingModel: [{ colId: "title", width: 300 }] },
        columnVisibility: { hiddenColIds: ["bp_id", "sp_id", "mb_id"] },
      }),
    );
  });
  await page.setViewportSize({ width: 1920, height: 844 });
  await openApp(page);
  const { widthOf, fills } = columnHelpers(page);
  await fills();
  expect(await widthOf("title")).toBe(300);
  expect((await widthOf("label")) / (await widthOf("artists"))).toBeCloseTo(
    2 / 3,
    1,
  );
});

for (const width of [320, 390]) {
  test(`a sync conflict's resolve action stays readable at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 844 });
    const { send } = await openApp(page);
    send({
      type: "git-sync-status",
      state: "conflict-requires-attention",
      message: "Local and upstream changes conflict",
      retryable: false,
    });
    // The sync status, grouped with the collection menu, says what to do.
    const resolve = page
      .locator(".collection-controls")
      .getByRole("button", { name: "Resolve conflict…", exact: true });
    await expect(resolve).toBeInViewport();
    const box = (await resolve.boundingBox())!;
    expect(box.x + box.width).toBeLessThanOrEqual(width);
    // Its visible label is all there: not truncated.
    const label = resolve.getByText("Resolve conflict…", { exact: true });
    await expect(label).toBeVisible();
    expect(await label.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
      true,
    );
    await resolve.click();
    await expect(
      page.getByRole("alertdialog", { name: "Resolve collection conflict" }),
    ).toBeVisible();
  });
}

test("the conflict dialog stays with its conflict, and sends nothing once it's over", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  const status = (state: string, message: string, retryable = false) =>
    send({ type: "git-sync-status", state, message, retryable });
  const conflict = (message: string) =>
    status("conflict-requires-attention", message);
  const resolve = page
    .locator(".collection-controls")
    .getByRole("button", { name: "Resolve conflict…", exact: true });
  const dialog = page.getByRole("alertdialog", {
    name: "Resolve collection conflict",
  });
  const resolutions = () =>
    messages.filter((message) => message.type === "resolve-git-conflict");

  // Edits (a play count, say) report local changes, which don't settle it: it stays
  // shown and its dialog open, also while a sync finds the conflict again.
  conflict("Local and upstream changes conflict");
  await resolve.click();
  await expect(dialog).toBeVisible();
  status("local-changes", "Changes will be synced within 5 minutes", true);
  await page.waitForTimeout(200);
  await expect(dialog).toBeVisible();
  await expect(resolve).toBeVisible();
  status("syncing", "Saving collection changes");
  await page.waitForTimeout(200);
  await expect(dialog).toBeVisible();
  conflict("Local and upstream changes conflict");
  await page.waitForTimeout(200);
  await expect(dialog).toBeVisible();
  await expect(resolve).toBeVisible();

  // A sync that ends the conflict closes it.
  status("syncing", "Saving collection changes");
  status("synced", "Repository is synchronized");
  await expect(dialog).toBeHidden();
  await expect(resolve).toHaveCount(0);

  // So does another conflict, and the first one coming back doesn't reopen it.
  conflict("Local and upstream changes conflict");
  await resolve.click();
  await expect(dialog).toBeVisible();
  conflict("Another conflict");
  await expect(dialog).toBeHidden();
  conflict("Local and upstream changes conflict");
  await expect(resolve).toBeVisible();
  await expect(dialog).toBeHidden();
  expect(resolutions()).toEqual([]);

  // The current conflict's dialog still resolves it.
  await resolve.click();
  await dialog
    .getByRole("button", { name: "Use upstream", exact: true })
    .click();
  await expect(dialog).toBeHidden();
  await expect.poll(resolutions).toEqual([
    expect.objectContaining({
      type: "resolve-git-conflict",
      strategy: "keep-upstream",
    }),
  ]);
});

test("a background sync's diverged histories offer a retry, not a resolution", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  send({
    type: "git-sync-status",
    state: "conflict-requires-attention",
    message:
      "Local and upstream histories diverged; retry to reconcile them safely",
    retryable: true,
  });
  const controls = page.locator(".collection-controls");
  await controls
    .getByRole("button", { name: "Sync conflict: Retry sync", exact: true })
    .click();
  await expect(
    controls.getByRole("button", { name: "Resolve conflict…", exact: true }),
  ).toHaveCount(0);
  await expect
    .poll(() => messages.filter((message) => message.type === "retry-git-sync"))
    .toHaveLength(1);
});

test("first-use and empty collection states offer next actions", async ({
  page,
}) => {
  await openApp(page, { noCollection: true });
  await expect(
    page.getByRole("heading", { name: "Create your first collection" }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Create collection", exact: true })
    .click();
  await expect(page.getByRole("dialog")).toBeVisible();
});

test("collections and repositories are named without their Windows paths", async ({
  page,
}) => {
  await openApp(page, { windowsPaths: true });
  const menuButton = page
    .locator(".collection-controls")
    .getByRole("button")
    .first();
  await expect(menuButton).toHaveText("collection");
  await menuButton.click();
  await expect(
    page.getByRole("menuitemradio", { name: "collection", exact: true }),
  ).toBeVisible();
  await page.getByRole("menuitem", { name: "Set remote…" }).click();
  await expect(
    page.getByRole("dialog", { name: "Remote for audit" }),
  ).toBeVisible();
});

test("a backslash in a Unix collection's file name is part of its name", async ({
  page,
}) => {
  await openApp(page, {
    extraCollections: ["/audit/A\\House.db", "/audit/House.db"],
  });
  await page
    .locator(".collection-controls")
    .getByRole("button")
    .first()
    .click();
  const items = page
    .getByRole("group", { name: "Collections" })
    .getByRole("menuitemradio");
  await expect(items).toHaveText(["collection", "A\\House", "House"]);
});

test("empty collections offer search and import", async ({ page }) => {
  await openApp(page, { empty: true });
  await expect(
    page.getByRole("heading", { name: "Your collection is empty" }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Search for music", exact: true })
    .click();
  await expect(
    page.getByRole("textbox", { name: /Search query/ }),
  ).toBeFocused();
});

test("the collection menu sets, changes and removes the repository's remote", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  const remoteUpdates = () =>
    messages.filter((message) => message.type === "set-git-remote");
  const lastUpdate = () => remoteUpdates().at(-1) as { id: number };
  const openMenu = () =>
    page.locator(".collection-controls").getByRole("button").first().click();
  const dialog = page.getByRole("dialog", { name: "Remote for audit" });
  const url = dialog.getByRole("textbox", { name: /Remote URL/ });

  // Enter saves, for the repository selected, and the dialog waits for the backend.
  await openMenu();
  await page.getByRole("menuitem", { name: "Set remote…" }).click();
  await expect(url).toHaveValue("");
  await url.fill("git@example.com:me/se");
  // The Enter that commits an input method editor's text doesn't save.
  await url.dispatchEvent("keydown", composingEnter);
  await expect(dialog).toBeVisible();
  await url.fill("git@example.com:me/sets.git");
  await url.press("Enter");
  await expect.poll(remoteUpdates).toEqual([
    expect.objectContaining({
      repo: "/audit",
      url: "git@example.com:me/sets.git",
    }),
  ]);
  await expect(dialog).toBeVisible();
  send({
    type: "set-git-remote-reply",
    id: lastUpdate().id,
    url: "git@example.com:me/sets.git",
  });
  await expect(dialog).toHaveCount(0);

  // A replacement that fails keeps the dialog open with the draft.
  send({
    type: "repos",
    repos: [{ path: "/audit", remote: "git@example.com:me/sets.git" }],
  });
  await openMenu();
  await page.getByRole("menuitem", { name: "Change remote…" }).click();
  await expect(url).toHaveValue("git@example.com:me/sets.git");
  await expect(dialog.getByRole("button", { name: "Save" })).toBeDisabled();
  await url.fill("git@example.com:me/private-sets.git");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect.poll(() => remoteUpdates().length).toBe(2);
  expect(lastUpdate()).toMatchObject({
    repo: "/audit",
    url: "git@example.com:me/private-sets.git",
  });
  send({ type: "error-reply", id: lastUpdate().id, message: "no access" });
  await expect(dialog.getByRole("button", { name: "Save" })).toBeEnabled();
  await expect(url).toHaveValue("git@example.com:me/private-sets.git");

  await dialog.getByRole("button", { name: "Remove" }).click();
  await expect.poll(() => remoteUpdates().length).toBe(3);
  expect(lastUpdate()).toMatchObject({ repo: "/audit", url: null });
  send({ type: "set-git-remote-reply", id: lastUpdate().id, url: null });
  await expect(dialog).toHaveCount(0);
});

test("Enter in the clone dialog clones the repository", async ({ page }) => {
  const { messages } = await openApp(page);
  await page
    .locator(".collection-controls")
    .getByRole("button")
    .first()
    .click();
  await page.getByRole("menuitem", { name: "Clone repository…" }).click();
  const dialog = page.getByRole("dialog", { name: "Clone a repository" });
  const url = dialog.getByRole("textbox", { name: "Git URL" });
  const clones = () =>
    messages.filter((message) => message.type === "clone-repo");
  await url.fill("https://example.com/me/se");
  // The Enter that commits an input method editor's text doesn't clone.
  await url.dispatchEvent("keydown", composingEnter);
  await expect(dialog).toBeVisible();
  await url.fill("https://example.com/me/sets.git");
  await url.press("Enter");
  await expect(dialog).toHaveCount(0);
  await expect
    .poll(clones)
    .toEqual([
      expect.objectContaining({ url: "https://example.com/me/sets.git" }),
    ]);
});

/** The playing row's progress, as set on its first element. */
const rowProgress = (page: Page, rowIndex: number) =>
  page
    .locator(`.ag-row.progress-bar[row-index="${rowIndex}"]`)
    .first()
    .evaluate((row) =>
      Number(row.style.getPropertyValue("--stereo-playback-progress")),
    );

/**
 * Lets the test stop the app's once-a-second playback updates (`setInterval`
 * with 1000 ms: the row progress and the footer's position) with
 * `window.__holdProgress`, so what it sees can't come from one of those.
 */
async function holdableProgressUpdates(page: Page) {
  await page.addInitScript(() => {
    const flags = window as unknown as { __holdProgress?: boolean };
    const setInterval = window.setInterval;
    window.setInterval = ((handler: TimerHandler, ms?: number) =>
      setInterval(() => {
        if (ms === 1000 && flags.__holdProgress) return;
        if (typeof handler === "function") handler();
      }, ms)) as typeof window.setInterval;
  });
}

const holdProgress = (page: Page) =>
  page.evaluate(() => {
    (window as unknown as { __holdProgress?: boolean }).__holdProgress = true;
  });

test(
  "the playing row shows how far the track has played",
  { tag: "@webkit" },
  async ({ page }) => {
    await openApp(page, { audio: "ok", audioSeconds: 4 });
    const sheets = await page.evaluate(
      () => document.adoptedStyleSheets.length,
    );
    await startPlayback(page);
    // Set on the row itself: WebKit restyles the whole page for a stylesheet change.
    await expect
      .poll(() => rowProgress(page, 0), { timeout: 5000 })
      .toBeGreaterThan(0);
    expect(await page.evaluate(() => document.adoptedStyleSheets.length)).toBe(
      sheets,
    );
  },
);

test(
  "the playing row shows its progress when it's rendered again",
  { tag: "@webkit" },
  async ({ page }) => {
    await holdableProgressUpdates(page);
    await openApp(page, { audio: "ok", audioSeconds: 240, trackCount: 200 });
    await startPlayback(page);
    const slider = page.getByRole("slider", {
      name: "Playback position",
      exact: true,
    });
    await expect(slider).toBeEnabled();
    await page.locator(".play-pause-button").click();
    await expect(page.locator(".play-pause-button")).toHaveAccessibleName(
      "Play",
    );
    const before = Number(await slider.getAttribute("aria-valuenow"));
    await holdProgress(page);

    // Seeks while the playing row is scrolled out of the grid, and so not rendered.
    // The grid's rows scroll in whichever of its elements scrolls vertically.
    const scrollGrid = (top: number) =>
      page
        .locator(".grid")
        .first()
        .evaluate((grid, top) => {
          const scroller = [...grid.querySelectorAll("*")].find(
            (element) =>
              element.scrollHeight > element.clientHeight + 100 &&
              getComputedStyle(element).overflowY !== "visible",
          );
          scroller!.scrollTop = top;
        }, top);
    const playingRow = page.locator('.ag-row[row-index="0"]');
    await scrollGrid(1e6);
    await expect(playingRow).toHaveCount(0);
    await slider.focus();
    await page.keyboard.press("ArrowRight");
    await expect
      .poll(async () => Number(await slider.getAttribute("aria-valuenow")))
      .toBeGreaterThan(before + 4);
    const after = Number(await slider.getAttribute("aria-valuenow"));
    await scrollGrid(0);
    await expect(playingRow.first()).toBeVisible();
    // Where it was sought to, not where it was when last rendered (before).
    expect(await rowProgress(page, 0)).toBeCloseTo(after / 240, 2);
  },
);

test(
  "a track skipped to starts its row's progress from the start",
  { tag: "@webkit" },
  async ({ page }) => {
    const { setAudio } = await openApp(page, {
      audio: "ok",
      audioSeconds: 30,
    });
    await startPlayback(page);
    const slider = page.getByRole("slider", {
      name: "Playback position",
      exact: true,
    });
    await expect(slider).toBeEnabled();
    await slider.focus();
    await page.keyboard.press("ArrowRight");
    await page.keyboard.press("ArrowRight");
    await expect
      .poll(() => rowProgress(page, 0))
      .toBeGreaterThanOrEqual(10 / 30);
    // The next track's audio doesn't load, so it never plays.
    setAudio("hold");
    await page
      .getByRole("button", { name: "Skip to next track", exact: true })
      .click();
    await expect(
      page.locator('.ag-row.progress-bar[row-index="1"]').first(),
    ).toBeVisible();
    expect(await rowProgress(page, 1)).toBe(0);
  },
);

test("unloaded rows do not expose ratings or playback highlights", async ({
  page,
}) => {
  await openApp(page, { holdRows: true });
  await expect(page.locator(".grid")).toBeVisible();
  await expect(page.locator(".grid").getByRole("radiogroup")).toHaveCount(0);
  await expect(page.locator(".grid .progress-bar")).toHaveCount(0);
});

test("reduced motion disables decorative animation", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await openApp(page);
  const animation = await page
    .locator(".background-player")
    .evaluate((element) => getComputedStyle(element).animationName);
  expect(animation).toBe("none");
});

/** The disco ball's canvas, as drawn: changes whenever it's redrawn differently. */
const discoBallPixels = (page: Page) =>
  page
    .locator("canvas.disco-ball")
    .evaluate((c: HTMLCanvasElement) => c.toDataURL());

/** Sets one of the disco ball's sliders in the settings menu with the keyboard. */
async function setDiscoBallSlider(page: Page, name: string, key: string) {
  await page.getByRole("button", { name: "Settings" }).click();
  const slider = page.getByRole("slider", { name });
  await slider.focus();
  await slider.press(key);
  await page.keyboard.press("Escape");
}

test("the disco ball is hidden unless asked for", async ({ page }) => {
  await openApp(page);
  await expect(page.locator("canvas.disco-ball")).toHaveCount(0);
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("switch", { name: "Disco ball" }).click();
  await expect(page.locator("canvas.disco-ball")).toBeVisible();
});

test("the disco ball hangs still unless asked to turn", async ({ page }) => {
  await openApp(page, { discoBall: true });
  const still = await discoBallPixels(page);
  await page.waitForTimeout(300);
  expect(await discoBallPixels(page)).toBe(still);

  await setDiscoBallSlider(page, "Rotation speed", "End");
  await expect
    .poll(() => discoBallPixels(page), { timeout: 2000 })
    .not.toBe(still);
});

/** The settings as stored, parsed. */
const storedSettings = (page: Page) =>
  page.evaluate(() => JSON.parse(localStorage.getItem("stereo_app_settings")!));

test("the visual effects reset to their defaults", async ({ page }) => {
  await openApp(page);
  // Hiding the background leaves its sliders disabled: the reset shows it again.
  await page.getByRole("button", { name: "Settings" }).click();
  const backgroundToggle = page.getByRole("switch", {
    name: "Background artwork",
  });
  await backgroundToggle.click();
  await expect(backgroundToggle).not.toBeChecked();
  const hint = page.getByText(
    "Resetting also shows the background artwork again.",
  );
  await expect(hint).toBeVisible();
  const reset = page.getByRole("button", { name: "Reset visual effects" });
  await reset.click();
  await expect(backgroundToggle).toBeChecked();
  await expect(hint).toBeHidden();
  await expect(reset).toBeDisabled();

  // Set back to its default, a setting is still stored: there's still something to reset.
  const blur = page.getByRole("slider", { name: "Background blur" });
  await blur.press("End");
  for (let i = 0; i < 20; i++) await blur.press("ArrowLeft");
  await expect(blur).toHaveAttribute("aria-valuenow", "100");
  await expect(reset).toBeEnabled();

  await page.getByRole("switch", { name: "Disco ball" }).click();
  const size = page.getByRole("slider", { name: "Ball size" });
  await size.press("End");
  await expect(size).toHaveAttribute("aria-valuenow", "100");
  await expect(page.locator("canvas.disco-ball")).toBeVisible();

  await reset.click();
  await expect(size).toHaveAttribute("aria-valuenow", "40");
  await expect(reset).toBeDisabled();
  await expect(page.locator("canvas.disco-ball")).toHaveCount(0);
  const stored = await storedSettings(page);
  for (const field of [
    "backgroundVideo",
    "backgroundPulse",
    "beatPulse",
    "background",
    "air",
    "discoBall",
  ])
    expect(stored).not.toHaveProperty(field);
});

test("a reset holds while another tab changes other settings", async ({
  context,
}) => {
  const first = await context.newPage();
  await openApp(first, { discoBall: true });
  const second = await context.newPage();
  await openApp(second);
  await expect(second.locator("canvas.disco-ball")).toBeVisible();

  await first.getByRole("button", { name: "Settings" }).click();
  await first.getByRole("button", { name: "Reset visual effects" }).click();
  await expect(first.locator("canvas.disco-ball")).toHaveCount(0);
  // The second tab still shows the ball: changing its shuffle stores just that.
  const shuffle = second.getByRole("button", { name: "Toggle shuffle play" });
  const shuffled = (await storedSettings(second)).shufflePlay;
  await shuffle.click();
  await expect
    .poll(async () => (await storedSettings(second)).shufflePlay)
    .toBe(!shuffled);
  expect(await storedSettings(second)).not.toHaveProperty("discoBall");
  await first.reload();
  await expect(first.locator(".collection-controls")).toBeVisible();
  await expect(first.locator("canvas.disco-ball")).toHaveCount(0);
});

test("settings stored with the old defaults have nothing to reset", async ({
  page,
}) => {
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_settings")) return;
    localStorage.setItem(
      "stereo_app_settings",
      JSON.stringify({
        appearance: "system",
        repoPath: "",
        collectionPath: "",
        backgroundVideo: true,
        backgroundPulse: 50,
        shufflePlay: false,
      }),
    );
  });
  await openApp(page);
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(
    page.getByRole("button", { name: "Reset visual effects" }),
  ).toBeDisabled();
  const stored = await storedSettings(page);
  expect(stored).not.toHaveProperty("backgroundVideo");
  expect(stored).not.toHaveProperty("backgroundPulse");
  expect(stored).not.toHaveProperty("beatPulse");
  await expect(
    page.getByRole("slider", { name: "Background pulse" }),
  ).toHaveAttribute("aria-valuenow", "0");
});

test("the nav bar shows how full the audio cache is", async ({ page }) => {
  const { send } = await openApp(page);
  const meter = page.getByRole("progressbar", { name: /^Audio cache/ });
  await expect(meter).toHaveCount(0);
  send({
    type: "audio-cache-usage",
    used_bytes: 3_200_000_000,
    limit_bytes: 10_000_000_000,
  });
  await expect(meter).toHaveAttribute("aria-valuenow", "32");
  // In the page's locale, which may use a decimal comma.
  await expect(meter).toHaveAccessibleName(/3[.,]2 GB of 10 GB used/);
  await expect(page.locator(".audio-cache-meter")).toContainText("32%");
  // Keyboard users get the tooltip too.
  await page.locator(".audio-cache-meter").focus();
  await expect(page.getByRole("tooltip")).toContainText(
    /3[.,]2 GB of 10 GB used/,
  );
  // A cache of less than a tenth of a GB isn't "0 GB".
  send({
    type: "audio-cache-usage",
    used_bytes: 42_000_000,
    limit_bytes: 10_000_000_000,
  });
  await expect(meter).toHaveAccessibleName(/42 MB of 10 GB used/);
  // A reconnect keeps it until the new usage arrives.
  send({
    type: "backend-info",
    version: "test",
    home_dir: "/home/test",
    audio_key: "test-key",
  });
  await expect(meter).toBeVisible();
});

test("on a phone the audio cache meter is in the settings", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const { send } = await openApp(page);
  send({
    type: "audio-cache-usage",
    used_bytes: 3_200_000_000,
    limit_bytes: 10_000_000_000,
  });
  const meter = page.getByRole("progressbar", { name: /^Audio cache/ });
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(meter).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(meter).toHaveCount(0);
});

test("the icon-only playlist menu marks a failed sync on its icon", async ({
  page,
}) => {
  const { send } = await openApp(page);
  send({
    type: "playlists",
    playlists: [
      {
        id: "p1",
        name: "Warmup",
        collection: "/audit/collection.db",
        filter_model: {},
        sort_model: [],
        limit: null,
        spotify: { auto_sync: true, playlist_id: "sp1" },
        youtube: null,
        updated_at: 1,
        spotify_status: { url: null, synced_at: null, error: "Forbidden" },
        youtube_status: null,
      },
    ],
  });
  const button = page.getByRole("button", { name: "Playlists", exact: true });
  await expect(button.locator(".astryx-status-dot")).toBeVisible();
  await expect(button.locator("svg").first()).toBeVisible();
});

test("a background pulse chosen before it defaulted to off is kept", async ({
  page,
}) => {
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_settings")) return;
    localStorage.setItem(
      "stereo_app_settings",
      JSON.stringify({
        appearance: "system",
        repoPath: "",
        collectionPath: "",
        shufflePlay: false,
        backgroundPulse: 80,
      }),
    );
  });
  await openApp(page);
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(
    page.getByRole("slider", { name: "Background pulse" }),
  ).toHaveAttribute("aria-valuenow", "80");
  // Stored again with the next change.
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Toggle shuffle play" }).click();
  await expect
    .poll(async () => (await storedSettings(page)).beatPulse)
    .toBe(80);
  expect(await storedSettings(page)).not.toHaveProperty("backgroundPulse");
});

test("the disco ball fits a short window, which keeps its cord setting", async ({
  page,
}) => {
  await page.setViewportSize({ width: 667, height: 375 });
  await openApp(page, { discoBall: true });
  await setDiscoBallSlider(page, "Cord length", "End");
  expect(
    await page.evaluate(
      () =>
        JSON.parse(localStorage.getItem("stereo_app_settings")!).discoBall.cord,
    ),
  ).toBe(400);
  const ball = page.locator("canvas.disco-ball");
  await expect
    .poll(() => ball.evaluate((c) => c.getBoundingClientRect().bottom))
    .toBeLessThanOrEqual(375);
  // Room again, and it hangs as low as asked.
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect
    .poll(() => ball.evaluate((c) => c.getBoundingClientRect().height))
    // The cord, the ring and cap (9px), the ball (40% of 900px) and its margin (4px).
    .toBe(400 + 9 + 360 + 4);
});

test("the disco ball shrinks below its smallest size to fit, then isn't drawn", async ({
  page,
}) => {
  await openApp(page, { discoBall: true });
  const ball = page.locator("canvas.disco-ball");
  await page.setViewportSize({ width: 667, height: 40 });
  await expect
    .poll(() => ball.evaluate((c) => c.getBoundingClientRect().bottom))
    .toBeLessThanOrEqual(40);
  await expect(ball).toBeVisible();
  await page.setViewportSize({ width: 667, height: 20 });
  await expect(ball).toBeHidden();
  await page.setViewportSize({ width: 667, height: 375 });
  await expect(ball).toBeVisible();
});

test("the disco ball is fainter behind a grid, and behind centred content it reaches", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openApp(page, { empty: true, discoBall: true });
  const ball = page.locator("canvas.disco-ball");
  // It ends above the empty state's text.
  await expect(ball).not.toHaveClass(/disco-ball-subdued/);
  await page.setViewportSize({ width: 667, height: 375 });
  await expect(ball).toHaveClass(/disco-ball-subdued/);
});

test("the disco ball is fainter behind the collection's rows", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openApp(page, { discoBall: true });
  await expect(page.locator("canvas.disco-ball")).toHaveClass(
    /disco-ball-subdued/,
  );
});

test("motion settings say they're off for those who prefer reduced motion", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await openApp(page, { discoBall: true });
  await page.getByRole("button", { name: "Settings" }).click();
  for (const name of ["Rotation speed", "Background pulse", "Wave duration"])
    await expect(page.getByRole("slider", { name })).toBeDisabled();
  await expect(
    page.getByRole("switch", { name: "Speaker air" }),
  ).toBeDisabled();
  // Not the others.
  await expect(page.getByRole("slider", { name: "Ball size" })).toBeEnabled();
});

test("the disco ball is redrawn for a display of another pixel density", async ({
  page,
}) => {
  // Moving the window to a display with another scale changes the ratio without
  // resizing it; the page hears of it through a media query on the old ratio.
  // (Chromium's emulation of another scale tells pages neither way.)
  await page.addInitScript(() => {
    const w = window as unknown as {
      testRatio: number;
      testRatioChanged: () => void;
    };
    w.testRatio = 1;
    const listeners = new Set<() => void>();
    w.testRatioChanged = () => listeners.forEach((listener) => listener());
    Object.defineProperty(window, "devicePixelRatio", {
      get: () => w.testRatio,
    });
    const matchMedia = window.matchMedia.bind(window);
    window.matchMedia = (query: string) => {
      if (!query.startsWith("(resolution:")) return matchMedia(query);
      const list = matchMedia("(min-width: 0px)");
      list.addEventListener = (_type: string, listener: unknown) =>
        void listeners.add(listener as () => void);
      list.removeEventListener = (_type: string, listener: unknown) =>
        void listeners.delete(listener as () => void);
      return list;
    };
  });
  await openApp(page, { discoBall: true });
  const ball = page.locator("canvas.disco-ball");
  const bitmapScale = () =>
    ball.evaluate(
      (c: HTMLCanvasElement) => c.width / c.getBoundingClientRect().width,
    );
  await expect.poll(bitmapScale).toBeCloseTo(1, 1);
  for (const ratio of [2, 3, 1.5]) {
    await page.evaluate((ratio) => {
      const w = window as unknown as {
        testRatio: number;
        testRatioChanged: () => void;
      };
      w.testRatio = ratio;
      w.testRatioChanged();
    }, ratio);
    await expect.poll(bitmapScale).toBeCloseTo(ratio, 1);
  }
});

test("metadata editing groups identifiers and explains invalid required fields", async ({
  page,
}) => {
  await openApp(page);
  await page
    .getByRole("button", { name: "Options for Example track 1", exact: true })
    .click();
  await page.getByRole("menuitem", { name: "Edit", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect(
    dialog.getByRole("button", { name: "Fill missing metadata" }),
  ).toBeVisible();
  await expect(
    dialog.getByRole("textbox", { name: "Spotify ID", exact: true }),
  ).toBeHidden();
  const title = dialog.getByRole("textbox", { name: /^Title/ });
  await title.fill("");
  await expect(title).toHaveAccessibleDescription(/Required/);
  await expect(
    dialog.getByRole("button", { name: "Save", exact: true }),
  ).toBeDisabled();
});

test("Tab moves between the edit dialog's fields", async ({ page }) => {
  await openApp(page);
  await page
    .getByRole("button", { name: "Options for Example track 1", exact: true })
    .click();
  await page.getByRole("menuitem", { name: "Edit", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: /^Title/ }).focus();
  await page.keyboard.press("Tab");
  await expect(
    dialog.getByRole("textbox", { name: "Artists", exact: true }),
  ).toBeFocused();
});

test("a validation reply for an abandoned edit doesn't enable saving after reopening", async ({
  page,
}) => {
  const { messages, send } = await openApp(page, { holdValidation: true });
  const openEdit = async () => {
    await page
      .getByRole("button", { name: "Options for Example track 1", exact: true })
      .click();
    await page.getByRole("menuitem", { name: "Edit", exact: true }).click();
  };
  await openEdit();
  const dialog = page.getByRole("dialog");
  const title = dialog.getByRole("textbox", { name: /^Title/ });
  await title.fill("Edited title");
  await expect
    .poll(() => messages.filter((m) => m.type === "validate-track").length)
    .toBeGreaterThan(0);
  const validation = messages.findLast((m) => m.type === "validate-track")!;
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(dialog).toHaveCount(0);

  await openEdit();
  await expect(title).toHaveValue("Example track 1");
  send({ type: "validate-track-reply", id: validation.id, is_valid: true });
  await page.waitForTimeout(300);
  await expect(
    dialog.getByRole("button", { name: "Save", exact: true }),
  ).toBeDisabled();
});

test("the collection grid keeps this tab's view after a search, whatever another tab saved", async ({
  page,
}) => {
  await openApp(page);
  const titleHeader = page.locator('.ag-header-cell[col-id="title"]');
  await titleHeader.getByText("Title", { exact: true }).click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
  // Another tab filters the collection down to nothing.
  await page.evaluate(() =>
    localStorage.setItem(
      "stereo_app_grid_state_v2",
      JSON.stringify({
        filter: {
          filterModel: {
            title: { filterType: "text", type: "contains", filter: "none" },
          },
        },
      }),
    ),
  );

  await page
    .getByRole("textbox", { name: /Search query/ })
    .fill("missing track");
  await page.keyboard.press("Enter");
  await page
    .getByRole("button", { name: "Back to collection", exact: true })
    .click();
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track 1", { exact: true }),
  ).toBeVisible();
  await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
  await expect(
    page.getByRole("heading", { name: "No tracks match these filters" }),
  ).toHaveCount(0);
});

test("empty search results provide a way back to the collection", async ({
  page,
}) => {
  await openApp(page);
  await page
    .getByRole("textbox", { name: /Search query/ })
    .fill("missing track");
  await page.keyboard.press("Enter");
  await expect(
    page.getByRole("heading", { name: "No tracks found", exact: true }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Back to collection", exact: true })
    .click();
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track 1", { exact: true }),
  ).toBeVisible();
});

test("filtered collections offer a working clear-filters action", async ({
  page,
}) => {
  await openApp(page);
  await page
    .locator('.ag-header-cell[col-id="title"] .ag-header-cell-filter-button')
    .click();
  await page
    .getByRole("textbox", { name: "Title Filter Value", exact: true })
    .fill("no match");
  await page.keyboard.press("Escape");
  await expect(
    page.getByRole("heading", {
      name: "No tracks match these filters",
      exact: true,
    }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Clear filters", exact: true })
    .click();
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track 1", { exact: true }),
  ).toBeVisible();
});

test("view summaries describe the grid operators and column names", () => {
  const sort_model = [{ colId: "release_date", sort: "desc" as const }];
  const summary = (filter_model: Record<string, unknown>) =>
    describeView({ filter_model, sort_model }, "toolbar");
  const text = (type: string) => ({
    filterType: "text",
    type,
    filter: "techno",
  });
  const number = (type: string, filter = 4) => ({
    filterType: "number",
    type,
    filter,
    filterTo: 5,
  });
  const date = (type: string) => ({
    filterType: "date",
    type,
    dateFrom: "2021-01-01 00:00:00",
    dateTo: "2022-01-01T00:00:00",
  });
  for (const [type, phrase] of Object.entries({
    contains: "contains",
    notContains: "doesn’t contain",
    startsWith: "starts with",
    endsWith: "ends with",
    equals: "is",
    notEqual: "isn’t",
  }))
    expect(summary({ artists: text(type) })).toBe(`Artist ${phrase} “techno”`);
  for (const [type, symbol, phrase] of [
    ["equals", "=", "on"],
    ["notEqual", "≠", "on any date except"],
    ["greaterThan", ">", "after"],
    ["greaterThanOrEqual", "≥", "on or after"],
    ["lessThan", "<", "before"],
    ["lessThanOrEqual", "≤", "on or before"],
  ]) {
    expect(summary({ play_count: number(type) })).toBe(`Plays ${symbol} 4`);
    expect(summary({ release_date: date(type) })).toBe(
      `Released ${phrase} 2021-01-01`,
    );
  }
  expect(
    summary({
      release_date: date("inRange"),
      rating: number("inRange"),
      bp_id: number("inRange"),
    }),
  ).toBe(
    "Released 2021-01-01 through 2022-01-01 · 4–5 stars · Beatport ID 4–5",
  );
  expect(
    summary({
      rating: number("greaterThan", 3),
      bpm: { ...number("inRange", 125), filterTo: 130 },
      genre: text("contains"),
    }),
  ).toBe("4+ stars · 125–130 BPM · Genre contains “techno”");
  expect(
    summary({
      release_date: {
        operator: "AND",
        conditions: [
          date("greaterThan"),
          { ...date("lessThan"), dateFrom: "2022-01-01" },
        ],
      },
    }),
  ).toBe("Released after 2021-01-01 and before 2022-01-01");
  expect(
    summary({
      release_date: {
        operator: "OR",
        conditions: [date("blank"), date("greaterThan")],
      },
    }),
  ).toBe("Release is blank or is after 2021-01-01");
  expect(
    summary({
      release_date: {
        operator: "OR",
        conditions: [date("lessThan"), date("blank")],
      },
    }),
  ).toBe("Release is before 2021-01-01 or is blank");
  expect(
    summary({
      bpm: {
        operator: "OR",
        conditions: [number("equals", 120), number("equals", 130)],
      },
    }),
  ).toBe("120 BPM or 130 BPM");
  const empty = { operator: "AND", conditions: [] };
  expect(summary({ genre: empty, title: text("contains") })).toBe(
    "Title contains “techno”",
  );
  expect(
    describeView({
      filter_model: { genre: empty },
      sort_model: [{ colId: "yt_id", sort: "asc" }],
    }),
  ).toBe("all tracks · by YouTube ID, A to Z");
  expect(summary({ rating: number("greaterThanOrEqual") })).toBe("4+ stars");
  expect(summary({ rating: number("greaterThan", 3.5) })).toBe("> 3.5 stars");
  expect(
    summary({ rating: number("equals", 1), bpm: number("equals", 120) }),
  ).toBe("1 star · 120 BPM");
  expect(
    summary({
      genre: { operator: "OR", conditions: [text("blank"), text("contains")] },
      rating: {
        operator: "AND",
        conditions: [number("notBlank"), number("lessThan")],
      },
    }),
  ).toBe(
    "Genre is blank or contains “techno” · Rating is not blank and < 4 stars",
  );
  expect(
    summary({ release_date: date("blank"), sp_id: text("futureOperator") }),
  ).toBe("Release is blank · Spotify ID (unsupported filter)");
});

test("incomplete saved filters keep their labels without showing missing values", () => {
  expect(
    describeView({
      filter_model: {
        title: { filterType: "text", type: "contains" },
        bpm: { filterType: "number", type: "inRange", filter: 120 },
        release_date: { filterType: "date", type: "equals" },
        genre: { conditions: [null] },
      },
      sort_model: [],
    }),
  ).toBe(
    "Title (unsupported filter) · BPM (unsupported filter) · Release (unsupported filter) · Genre (unsupported filter) · unsorted",
  );
});

test("saved views use readable labels even for fields outside the collection grid", () => {
  expect(
    describeView({
      filter_model: {
        mix_name: { filterType: "text", type: "contains", filter: "dub" },
      },
      sort_model: [
        { colId: "length", sort: "asc" },
        { colId: "constructor", sort: "desc" },
      ],
    }),
  ).toBe(
    "Mix contains “dub” · by Length, low to high, then Unknown column, Z to A",
  );
});

test("only the playlist description includes the default order and limit", () => {
  const view = {
    filter_model: {},
    sort_model: [{ colId: "release_date", sort: "desc" as const }],
    limit: 50,
  };
  expect(describeView(view)).toBe(
    "all tracks · by Release, newest first · first 50",
  );
  expect(describeView(view, "toolbar")).toBe("");
  expect(describeView({ ...view, sort_model: [] }, "toolbar")).toBe("unsorted");
  expect(describeView({ ...view, sort_model: [] })).toBe(
    "all tracks · unsorted · first 50",
  );
  expect(
    describeView(
      {
        ...view,
        sort_model: [
          ...view.sort_model,
          { colId: "bpm", sort: "asc" },
          { colId: "artists", sort: "desc" },
          { colId: "last_played", sort: "asc" },
          { colId: "play_count", sort: "desc" },
        ],
      },
      "toolbar",
    ),
  ).toBe(
    "by Release, newest first, then BPM, low to high, then Artist, Z to A, then Last played, oldest first, then Plays, high to low",
  );
});

test("the unlabeled playback controls header cannot sort the collection", async ({
  page,
}) => {
  await openApp(page);
  await page.locator('.ag-header-cell[col-id="yt_id"]').click();
  await expect(
    page.locator('.ag-header-cell[col-id="release_date"]'),
  ).toHaveAttribute("aria-sort", "descending");
  await expect(page.locator(".view-summary")).toHaveCount(0);
});

test("a crowded collection toolbar never wraps because of the summary @webkit", async ({
  page,
}) => {
  const { send } = await openApp(page);
  // The collection is open: opening it clears any playlists sent before.
  await expect(page.locator('.ag-row[row-index="0"]')).toBeVisible();
  const name =
    "Friday night warmup at the harbour club, deep and dubby selection";
  send({
    type: "playlists",
    playlists: [
      {
        ...warmup,
        name,
        filter_model: {},
        sort_model: [
          { colId: "title", sort: "asc" },
          { colId: "artists", sort: "asc" },
          { colId: "bpm", sort: "desc" },
        ],
      },
    ],
  });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name }).click();
  await page.getByRole("button", { name: "Select all", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Deselect all", exact: true }),
  ).toBeVisible();
  const trigger = page.locator(".view-summary-trigger");
  await expect(trigger).toContainText("then BPM");
  // Sweep the toolbar directly so both engines can check every pixel around a wrap.
  const measurements = await trigger.evaluate((el) => {
    const toolbar = el.closest<HTMLElement>(".collection-toolbar")!;
    const summary = el.closest<HTMLElement>(".view-summary")!;
    const sizes = [];
    for (let width = 1100; width >= 850; width--) {
      toolbar.style.width = `${width}px`;
      const withSummary = toolbar.clientHeight;
      const available = summary.clientWidth;
      summary.style.display = "none";
      const withoutSummary = toolbar.clientHeight;
      summary.style.removeProperty("display");
      sizes.push({ width, withSummary, withoutSummary, available });
    }
    toolbar.style.removeProperty("width");
    return sizes;
  });
  expect(
    measurements.filter((m) => m.withSummary !== m.withoutSummary),
  ).toEqual([]);
  const crowded = measurements.find(
    (m) => m.available > 40 && m.available < 60,
  )!;
  await page.locator(".collection-toolbar").evaluate((toolbar, width) => {
    toolbar.style.width = `${width}px`;
  }, crowded.width);
  await expect(trigger).toHaveCount(0);
  await page.getByRole("button", { name: "Columns", exact: true }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("button", { name, exact: true })).toBeFocused();
});

test("the summary tooltip follows short text above the toolbar @webkit", async ({
  page,
}) => {
  await openApp(page);
  await titleColumn(page).getByText("Title", { exact: true }).click();
  const trigger = page.locator(".view-summary-trigger");
  await expect(trigger).toHaveText("by Title, A to Z");
  const box = (await trigger.boundingBox())!;
  expect(box.width).toBeLessThan(150);
  await page.getByRole("button", { name: "Columns", exact: true }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(trigger).toBeFocused();
  const tooltip = page.getByRole("tooltip", { name: "by Title, A to Z" });
  await expect(tooltip).toBeVisible();
  await expect
    .poll(async () => {
      const bounds = await tooltip.boundingBox();
      return bounds && bounds.y + bounds.height;
    })
    .toBeLessThanOrEqual(box.y);
});

test("a long filter summary fits beside the count and opens by keyboard", async ({
  page,
}) => {
  const value = "a very long track title ".repeat(9).trim();
  await page.addInitScript(
    (filter) =>
      localStorage.setItem(
        "stereo_app_grid_state_v2",
        JSON.stringify({
          sort: { sortModel: [{ colId: "release_date", sort: "desc" }] },
          filter: {
            filterModel: {
              title: { filterType: "text", type: "contains", filter },
            },
          },
        }),
      ),
    value,
  );
  await openApp(page);
  const summary = page.locator(".view-summary-trigger");
  const full = `Title contains “${value}”`;
  await expect(summary).toHaveText(full);
  const text = summary.getByText(full, { exact: true });
  expect(
    await text.evaluate(
      (el) =>
        el.scrollWidth > el.clientWidth &&
        getComputedStyle(el).textOverflow === "ellipsis",
    ),
  ).toBe(true);
  const columns = page.getByRole("button", { name: "Columns", exact: true });
  await columns.focus();
  await page.keyboard.press("ArrowRight");
  await expect(summary).toBeFocused();
  await expect(page.getByRole("tooltip", { name: full })).toBeVisible();
  await page.setViewportSize({ width: 650, height: 800 });
  await expect(summary).toBeHidden();
  await page.setViewportSize({ width: 1280, height: 800 });
  await expect(summary).toBeVisible();
  await page
    .getByRole("button", { name: "Reset filters and sorting", exact: true })
    .click();
  await expect(summary).toHaveCount(0);
});

test("resetting filters and sorting keeps the displayed columns", async ({
  page,
}) => {
  const { messages } = await openApp(page);
  const clear = page.getByRole("button", {
    name: "Reset filters and sorting",
    exact: true,
  });
  await expect(clear).toHaveCount(0);
  await expect(page.locator(".view-summary")).toHaveCount(0);

  await page.getByRole("button", { name: "Columns", exact: true }).click();
  await page.getByRole("menuitemcheckbox", { name: "Genre" }).click();
  await page.keyboard.press("Escape");
  const genreHeader = page.locator('.ag-header-cell[col-id="genre"]');
  await expect(genreHeader).toHaveCount(0);

  const titleHeader = page.locator('.ag-header-cell[col-id="title"]');
  await titleHeader.getByText("Title", { exact: true }).click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
  await titleHeader.locator(".ag-header-cell-filter-button").click();
  await page
    .getByRole("textbox", { name: "Title Filter Value", exact: true })
    .fill("no match");
  await page.keyboard.press("Escape");
  await expect(
    page.getByRole("heading", { name: "No tracks match these filters" }),
  ).toBeVisible();

  await expect(page.locator(".view-summary-trigger")).toHaveText(
    "Title contains “no match” · by Title, A to Z",
  );

  // From the keyboard, focus moves on to the View menu as the button goes away.
  const before = messages.length;
  await clear.focus();
  await page.keyboard.press("Enter");
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track 1", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Columns", exact: true }),
  ).toBeFocused();
  // One page query, for the final view, not one per change (besides the playback
  // queue's refresh, which asks for up to 10000 rows).
  expect(
    messages
      .slice(before)
      .filter(
        (message) => message.type === "get-rows" && message.endRow === 100,
      ),
  ).toEqual([
    expect.objectContaining({
      filterModel: {},
      sortModel: [
        expect.objectContaining({ colId: "release_date", sort: "desc" }),
      ],
    }),
  ]);
  await expect(titleHeader).toHaveAttribute("aria-sort", "none");
  await expect(
    page.locator('.ag-header-cell[col-id="release_date"]'),
  ).toHaveAttribute("aria-sort", "descending");
  await expect(genreHeader).toHaveCount(0);
  await expect(clear).toHaveCount(0);
});

test("an unsorted view stays unsorted back from a search", async ({ page }) => {
  await openApp(page, { searchResults: [] });
  const release = page.locator('.ag-header-cell[col-id="release_date"]');
  await expect(release).toHaveAttribute("aria-sort", "descending");
  await release.getByText("Release", { exact: true }).click();
  await expect(release).toHaveAttribute("aria-sort", "none");
  await expect(page.locator(".view-summary-trigger")).toHaveText("unsorted");

  await page.getByRole("textbox", { name: /Search query/ }).fill("results");
  await page.keyboard.press("Enter");
  const exit = page.getByRole("button", { name: "Exit search", exact: true });
  await expect(exit).toBeVisible();
  await expect(page.locator(".view-summary")).toHaveCount(0);
  await exit.click();
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track", { exact: false }),
  ).toBeVisible();
  await expect(release).toHaveAttribute("aria-sort", "none");
  await expect(page.locator(".view-summary-trigger")).toHaveText("unsorted");
});

test("a sort restored from the last session can be reset", async ({ page }) => {
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_grid_state_v2")) return;
    localStorage.setItem(
      "stereo_app_grid_state_v2",
      JSON.stringify({
        sort: { sortModel: [{ colId: "title", sort: "asc" }] },
      }),
    );
  });
  await openApp(page);
  const titleHeader = page.locator('.ag-header-cell[col-id="title"]');
  await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
  await page
    .getByRole("button", { name: "Reset filters and sorting", exact: true })
    .click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "none");
  await expect(
    page.locator('.ag-header-cell[col-id="release_date"]'),
  ).toHaveAttribute("aria-sort", "descending");
});

test("grid arrow keys move between rows without skipping playback", async ({
  page,
}) => {
  const { messages } = await openApp(page);
  const first = page.locator('.ag-row[row-index="0"] [col-id="title"]');
  await first.focus();
  const before = messages.filter(
    (message) => message.type === "get-track-info",
  ).length;
  await page.keyboard.press("ArrowDown");
  await expect(
    page.locator('.ag-row[row-index="1"] [col-id="title"]'),
  ).toBeFocused();
  expect(
    messages.filter((message) => message.type === "get-track-info"),
  ).toHaveLength(before);
});

test("single-key shortcuts still work after clicking a button or a grid row", async ({
  page,
}) => {
  await openApp(page);
  const shuffle = page.getByRole("button", {
    name: "Toggle shuffle play",
    exact: true,
  });
  await page.locator(".play-pause-button").click();
  const artwork = page.locator(".background-player");
  await expect(artwork).toHaveCount(1);
  await page.keyboard.press("b");
  await expect(artwork).toHaveCount(0);
  await page.locator('.ag-row[row-index="2"] [col-id="title"]').click();
  await page.keyboard.press("s");
  await expect(shuffle).toHaveAttribute("aria-pressed", "true");
});

test("waveform arrow keys seek five seconds instead of triggering global shortcuts", async ({
  page,
}) => {
  await openApp(page, { audio: "ok", audioSeconds: 240 });
  await startPlayback(page);
  const slider = page.getByRole("slider", {
    name: "Playback position",
    exact: true,
  });
  await expect(slider).toBeEnabled();
  await page.locator(".play-pause-button").click();
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName("Play");
  await slider.focus();
  // Playback may have got past the first second, or the position not caught up with it.
  await page.keyboard.press("Home");
  await expect(slider).toHaveAttribute("aria-valuenow", "0");
  await page.keyboard.press("ArrowRight");
  // One step is 5 seconds, and the arrow key doesn't also skip tracks.
  await expect(slider).toHaveAttribute("aria-valuenow", "5");
  await expect(page.getByText("00:05", { exact: true })).toBeVisible();
});

test("connecting YouTube asks which login to use when several are logged in", async ({
  page,
}) => {
  const { messages } = await openApp(page);
  await page.getByRole("button", { name: /^YouTube:/ }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Connect", exact: true }).click();
  await dialog.getByRole("radio", { name: /Work Channel/ }).check();
  await dialog.getByRole("button", { name: "Connect", exact: true }).click();
  await expect(
    dialog.getByText(
      "Playlists are created as Work Channel (@work) in Firefox (work).",
    ),
  ).toBeVisible();
  const connects = messages.filter((m) => m.type === "connect-youtube-session");
  expect(connects.map((m) => m.login)).toEqual([
    undefined,
    "/p/work/cookies.sqlite",
  ]);
});

test("loading the page selects the first track without playing it", async ({
  page,
}) => {
  const { audioRequests, messages } = await openApp(page, { audio: "ok" });
  await expect(page.locator('.ag-row[row-index="0"]')).toBeVisible();
  // Give a wrongly started track time to be requested.
  await page.waitForTimeout(500);
  expect(audioRequests).toEqual([]);
  expect(audioQueues(messages)).toEqual([]);
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName("Play");
  await page.keyboard.press("p");
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/audit0?key=test-key");
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName(
    "Pause",
  );
});

function audioQueues(messages: Record<string, unknown>[]) {
  return messages
    .filter((m) => m.type === "set-audio-queue")
    .map((m) => m.yt_ids);
}

test("skipping while buffering replaces the audio queue and reconnect restores it", async ({
  page,
}) => {
  const { messages, disconnect } = await openApp(page, { trackCount: 6 });
  await startPlayback(page);
  const latest = () => audioQueues(messages).at(-1);
  await expect.poll(latest).toEqual(["audit0", "audit1", "audit2"]);
  for (let i = 0; i < 5; i++) await page.keyboard.press("ArrowDown");
  const final = ["audit5", "audit0", "audit1"];
  await expect.poll(latest).toEqual(final);
  const count = audioQueues(messages).length;
  await disconnect();
  await expect.poll(() => audioQueues(messages).slice(count)).toEqual([final]);
});

test("a paused queue survives a reconnect without sending on pause", async ({
  page,
}) => {
  const { messages, disconnect } = await openApp(page, {
    audio: "ok",
    audioSeconds: 60,
  });
  await startPlayback(page);
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Pause");
  const ids = ["audit0", "audit1", "audit2"];
  await expect.poll(() => audioQueues(messages)).toEqual([ids]);
  await button.click();
  await expect(button).toHaveAccessibleName("Play");
  expect(audioQueues(messages)).toEqual([ids]);
  await disconnect();
  await expect.poll(() => audioQueues(messages)).toEqual([ids, ids]);
  await expect(button).toHaveAccessibleName("Play");
});

test("shuffle updates upcoming audio in playback order", async ({ page }) => {
  const { messages } = await openApp(page, { trackCount: 4 });
  await startPlayback(page);
  const latest = () => audioQueues(messages).at(-1);
  await expect.poll(latest).toEqual(["audit0", "audit1", "audit2"]);
  // Fisher-Yates with j = floor(i/2) gives [2, 0, 3, 1].
  await page.evaluate(() => {
    Math.random = () => 0.4;
  });
  await page.getByRole("button", { name: "Toggle shuffle play" }).click();
  await expect.poll(latest).toEqual(["audit0", "audit3", "audit1"]);
  await page.keyboard.press("ArrowDown");
  await expect.poll(latest).toEqual(["audit3", "audit1", "audit2"]);
});

test("plays downloaded audio, prefetching and advancing on its own", async ({
  page,
}) => {
  const { audioRequests, messages } = await openApp(page, { audio: "ok" });
  await startPlayback(page);
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/audit0?key=test-key");
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName(
    "Pause",
  );
  await expect
    .poll(() => audioQueues(messages))
    .toContainEqual(["audit0", "audit1", "audit2"]);
  expect(audioRequests.some((request) => request.startsWith("HEAD "))).toBe(
    false,
  );
  // The 1s track ends and the engine starts the next one itself.
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/audit1?key=test-key");
  await expect
    .poll(() => audioQueues(messages))
    .toContainEqual(["audit1", "audit2", "audit3"]);
});

test("skips tracks whose audio can't be downloaded, and stops after three in a row", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page, { audio: "fail" });
  await startPlayback(page);
  await expect(
    toastText(
      page,
      "Couldn't download this track's audio, skipping it: yt-dlp failed",
      { exact: true },
    ).first(),
  ).toBeVisible();
  await expect(
    toastText(
      page,
      "Couldn't download the audio of 3 tracks in a row, stopping: yt-dlp failed",
      { exact: true },
    ),
  ).toBeVisible();
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName("Play");
  const played = new Set(
    audioRequests
      .filter((r) => r.startsWith("GET "))
      .map((r) => r.split("?")[0]),
  );
  expect([...played].sort()).toEqual([
    "GET /audio/audit0",
    "GET /audio/audit1",
    "GET /audio/audit2",
  ]);
});

test("a track paused while it downloads stays paused if the download fails", async ({
  page,
}) => {
  const { audioRequests, heldAudio, setAudio } = await openApp(page);
  await startPlayback(page);
  await expect.poll(() => heldAudio.length).toBeGreaterThan(0);
  const button = page.locator(".play-pause-button");
  await button.click();
  await expect(button).toHaveAccessibleName("Play");
  setAudio("fail");
  for (const route of heldAudio.splice(0))
    await route.fulfill({ status: 502, body: "yt-dlp failed" });
  await expect(
    toastText(page, "Couldn't download this track's audio: yt-dlp failed", {
      exact: true,
    }),
  ).toBeVisible();
  await expect(button).toHaveAccessibleName("Play");
  expect(audioRequests.filter((r) => !r.includes("/audit0?"))).toEqual([]);
});

test("play retries a track whose download failed", async ({ page }) => {
  const { audioRequests, setAudio } = await openApp(page, {
    audio: "fail",
    audioSeconds: 240,
  });
  await startPlayback(page);
  await expect(
    toastText(
      page,
      "Couldn't download the audio of 3 tracks in a row, stopping: yt-dlp failed",
      { exact: true },
    ),
  ).toBeVisible();
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Play");
  setAudio("ok");
  const before = audioRequests.length;
  await button.click();
  await expect(button).toHaveAccessibleName("Pause");
  expect(audioRequests.slice(before)).toContain(
    "GET /audio/audit2?key=test-key",
  );
});

test("shows the playing track's thumbnail, blurred, behind the app", async ({
  page,
}) => {
  await openApp(page);
  const background = page.locator(".background-player");
  await expect(background).toHaveCSS(
    "background-image",
    'url("https://i.ytimg.com/vi/audit0/mqdefault.jpg")',
  );
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("switch", { name: "Background artwork" }).click();
  await expect(background).toHaveCount(0);
});

test(
  "hovering the playing track's thumbnail shows it large, centered",
  { tag: "@webkit" },
  async ({ page }) => {
    await openApp(page);
    await page.route(
      "https://i.ytimg.com/vi/audit0/maxresdefault.jpg",
      (route) =>
        route.fulfill({
          contentType: "image/svg+xml",
          body: '<svg xmlns="http://www.w3.org/2000/svg" width="640" height="360"/>',
        }),
    );
    await page
      .getByRole("img", { name: "Thumbnail of the playing track" })
      .hover();
    const card = page.getByRole("dialog", {
      name: "Thumbnail of the playing track",
    });
    await expect(card).toBeVisible();
    // Measured once it has finished scaling in.
    await card.evaluate((el) =>
      Promise.all(el.getAnimations({ subtree: true }).map((a) => a.finished)),
    );
    const box = (await card.boundingBox())!;
    const viewport = page.viewportSize()!;
    expect(box.width).toBeCloseTo(640, 0);
    expect(box.x + box.width / 2).toBeCloseTo(viewport.width / 2, 0);
    expect(box.y + box.height / 2).toBeCloseTo(viewport.height / 2, 0);
  },
);

test(
  "the large thumbnail stays closed after Escape though it covered the thumbnail",
  { tag: "@webkit" },
  async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await openApp(page);
    await page.route(
      "https://i.ytimg.com/vi/audit0/maxresdefault.jpg",
      (route) =>
        route.fulfill({
          contentType: "image/svg+xml",
          body: '<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="720"/>',
        }),
    );
    const thumbnail = page.getByRole("img", {
      name: "Thumbnail of the playing track",
    });
    const card = page.getByRole("dialog", {
      name: "Thumbnail of the playing track",
    });
    await thumbnail.hover();
    await expect(card).toBeVisible();
    await card.evaluate((el) =>
      Promise.all(el.getAnimations({ subtree: true }).map((a) => a.finished)),
    );
    // The large thumbnail covers the pointer.
    const trigger = (await thumbnail.boundingBox())!;
    const box = (await card.boundingBox())!;
    const [x, y] = [
      trigger.x + trigger.width / 2,
      trigger.y + trigger.height / 2,
    ];
    expect(x > box.x && x < box.x + box.width).toBe(true);
    expect(y > box.y && y < box.y + box.height).toBe(true);
    await page.keyboard.press("Escape");
    await expect(card).toBeHidden();
    // Past the hover delay, with the pointer still where it was.
    await page.waitForTimeout(1000);
    await expect(card).toBeHidden();
    // Leaving the thumbnail and coming back opens it again.
    await page.mouse.move(640, 100);
    await thumbnail.hover();
    await expect(card).toBeVisible();
  },
);

test("the speakers' clearance doesn't wrap the header where it would fit", async ({
  page,
}) => {
  const { send } = await openApp(page);
  const oneRow = () =>
    page.evaluate(() => {
      const top = (selector: string) =>
        document.querySelector(selector)!.getBoundingClientRect().top;
      return Math.abs(top(".collection-controls") - top(".nav-controls")) < 4;
    });
  const stackToMenu = () =>
    page.evaluate(
      () =>
        document.querySelector(".collection-group")!.getBoundingClientRect()
          .left -
        document
          .querySelector(".speaker-stack:not(.speaker-stack-mirrored)")!
          .getBoundingClientRect().right,
    );
  // Below its breakpoint there's no clearance, and the header fits as before.
  await page.setViewportSize({ width: 990, height: 800 });
  expect(await oneRow()).toBe(true);
  expect(await stackToMenu()).toBe(8);
  // From it, the clearance fits even with the widest sync status beside the
  // Tailscale button and the audio cache meter.
  await page.setViewportSize({ width: 1360, height: 800 });
  send({
    type: "audio-cache-usage",
    used_bytes: 3_200_000_000,
    limit_bytes: 10_000_000_000,
  });
  send({
    type: "tailscale",
    status: { state: "serving", url: "https://stereo.example.ts.net" },
  });
  send({
    type: "git-sync-status",
    state: "authentication-required",
    message: "Authentication required",
    retryable: true,
  });
  await expect(
    page.getByRole("button", {
      name: "Authentication required: Retry sync",
      exact: true,
    }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: /^Tailnet/ })).toBeVisible();
  expect(await oneRow()).toBe(true);
  expect(await stackToMenu()).toBe(24);
});

test("the rotating background covers the window's corners, even without blur", async ({
  page,
}) => {
  await openApp(page);
  const background = page.locator(".background-player");
  await expect(background).toHaveCount(1);
  // Window shapes from portrait phones to ultra-wide monitors.
  for (const [width, height] of [
    [320, 844],
    [390, 844],
    [844, 320],
    [1000, 1000],
    [1440, 900],
    [3440, 1440],
    [3840, 1080],
    [1920, 400],
    [300, 1300],
    [2000, 200],
  ]) {
    await page.setViewportSize({ width, height });
    const uncovered = await background.evaluate((element: HTMLElement) => {
      // Without blur there's no margin past the window, and without beats no swelling:
      // at the animation's start it is scaled least and rotated most.
      element.style.setProperty("--background-blur", "0");
      for (const animation of element.getAnimations()) {
        animation.pause();
        animation.currentTime = 0;
      }
      const style = getComputedStyle(element);
      const matrix = new DOMMatrix(style.transform).multiply(
        new DOMMatrix(`scale(${style.scale === "none" ? 1 : style.scale})`),
      );
      const inverse = matrix.inverse();
      const [left, top] = [element.offsetLeft, element.offsetTop];
      const [w, h] = [element.offsetWidth, element.offsetHeight];
      const [cx, cy] = [left + w / 2, top + h / 2];
      return [
        [0, 0],
        [innerWidth, 0],
        [0, innerHeight],
        [innerWidth, innerHeight],
      ].filter(([x, y]) => {
        const p = inverse.transformPoint(new DOMPoint(x - cx, y - cy));
        return Math.abs(p.x) > w / 2 || Math.abs(p.y) > h / 2;
      });
    });
    expect(uncovered, `${width}×${height}`).toEqual([]);
  }
});

test("the logo builds up into a speaker stack with the volume, without moving the header", async ({
  page,
}) => {
  await openApp(page);
  const stack = page.getByRole("img", { name: "Stereo" });
  const cabinets = stack.locator("svg > g");
  // Its mirror image at the other end of the header: a stereo pair.
  const mirrored = page.locator(".speaker-stack-mirrored");
  const mirroredCabinets = mirrored.locator("svg > g");
  const slider = page.getByRole("slider", { name: "Volume" });
  const mute = page.getByRole("button", { name: "Mute" });
  const collection = page.locator(".collection-controls > :nth-child(2)");
  const collectionLeft = async () => (await collection.boundingBox())!.x;

  // Full volume by default: the logo's cabinet, two more beside it, two bass bins under them.
  await expect(cabinets).toHaveCount(5);
  await expect(mirroredCabinets).toHaveCount(5);
  await expect(mirrored).toHaveCSS("scale", "-1 1");
  const viewport = page.viewportSize()!;
  const [leftBox, rightBox] = [
    (await stack.boundingBox())!,
    (await mirrored.boundingBox())!,
  ];
  expect(leftBox.y).toBe(rightBox.y);
  expect(leftBox.x).toBeCloseTo(
    viewport.width - rightBox.x - rightBox.width,
    0,
  );
  const left = await collectionLeft();
  // However big the stack, it keeps the logo's box in the layout.
  expect(leftBox.width).toBe(28);
  expect(leftBox.height).toBe(28);

  await slider.focus();
  await page.keyboard.press("Home");
  await expect(cabinets).toHaveCount(1);
  await expect(mirroredCabinets).toHaveCount(1);
  expect(await collectionLeft()).toBe(left);

  await page.keyboard.press("End");
  await expect(cabinets).toHaveCount(5);
  await mute.click();
  await expect(cabinets).toHaveCount(1);
  await mute.click();
  await expect(cabinets).toHaveCount(5);

  // Behind the app's content.
  for (const s of [stack, mirrored]) {
    await expect(s).toHaveCSS("z-index", "-1");
    await expect(s).toHaveCSS("pointer-events", "none");
  }
  // The controls they run under are frosted over, to stay readable.
  await expect(page.getByRole("button", { name: "Settings" })).toHaveCSS(
    "backdrop-filter",
    "blur(8px)",
  );
});

test("offers only mute where the page can't set the volume (iOS)", async ({
  page,
}) => {
  // WebKit on iOS keeps an assigned volume for now and restores the old one in
  // a task it queues, so reading it back right away says it worked.
  await page.addInitScript(() => {
    const native = Object.getOwnPropertyDescriptor(
      HTMLMediaElement.prototype,
      "volume",
    )!;
    const assigned = new WeakMap<HTMLMediaElement, number>();
    Object.defineProperty(HTMLMediaElement.prototype, "volume", {
      configurable: true,
      get(this: HTMLMediaElement) {
        return assigned.get(this) ?? (native.get!.call(this) as number);
      },
      set(this: HTMLMediaElement, volume: number) {
        assigned.set(this, volume);
        setTimeout(() => assigned.delete(this));
      },
    });
  });
  await openApp(page);
  const mute = page.getByRole("button", { name: "Mute" });
  await expect(mute).toBeVisible();
  // Longer than the app gives a reversion to land.
  await page.waitForTimeout(1000);
  await expect(page.getByRole("slider", { name: "Volume" })).toHaveCount(0);
  // The stacks don't claim a volume that isn't applied: they're the logo alone.
  await expect(
    page.getByRole("img", { name: "Stereo" }).locator("svg > g"),
  ).toHaveCount(1);
  await expect(page.locator(".speaker-stack-mirrored svg > g")).toHaveCount(1);

  await mute.click();
  await expect(mute).toHaveAttribute("aria-pressed", "true");
});

test("explains that playback needs yt-dlp when the backend can't download audio", async ({
  page,
}) => {
  await openApp(page, { audio: "off" });
  await expect(
    page.getByText("Playback needs yt-dlp", { exact: true }),
  ).toBeVisible();
});

for (const banner of [false, true])
  test(`under the macOS desktop app's title bar, its strip stays clear${banner ? ", above a banner" : ""}`, async ({
    page,
  }) => {
    await openApp(page, { audio: banner ? "off" : "hold" });
    // What desktop/src-tauri/src/title_bar.rs sets while the title bar is over the page
    // (WebKit runs the app's script with the root element there, Chromium before it is).
    await page.evaluate(() => {
      document.documentElement.dataset.titleBar = "overlay";
    });
    const top = async (locator: Locator) => (await locator.boundingBox())!.y;
    const header = page.locator(".app-header");
    // The first thing under the strip: the banner, when there is one, else the header.
    const first = banner
      ? page.getByText("Playback needs yt-dlp", { exact: true })
      : header;
    await expect(first).toBeVisible();
    expect(await top(first)).toBeGreaterThanOrEqual(28);
    expect(await top(header)).toBeGreaterThanOrEqual(28);
    // Still exactly as tall as the window: nothing scrolls the strip away.
    const [scrollHeight, innerHeight] = await page.evaluate(() => [
      document.scrollingElement!.scrollHeight,
      window.innerHeight,
    ]);
    expect(scrollHeight).toBe(innerHeight);
    const footer = page.getByRole("button", { name: "Play", exact: true });
    expect((await footer.boundingBox())!.y).toBeLessThan(innerHeight);

    // In full screen there is no title bar until it slides in, and no strip.
    await page.evaluate(() => {
      document.documentElement.dataset.titleBar = "hidden";
    });
    await expect.poll(() => top(first)).toBeLessThan(28);
  });

test("shows the playing track's download progress in its waveform, and each track's in its row", async ({
  page,
}) => {
  const { send, audioRequests } = await openApp(page);
  await startPlayback(page);
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/audit0?key=test-key");
  const waveform = page.getByRole("slider", { name: "Playback position" });
  const rowButton = (index: number) =>
    page.locator(`.ag-row[row-index="${index}"] .audio-cache-button`);
  await expect(waveform).toBeVisible();
  await expect(rowButton(0)).toHaveAccessibleName("Download");

  // Downloads of other tracks (prefetching) only show in their rows.
  send({
    type: "audio-download",
    yt_id: "audit1",
    status: "downloading",
    progress: 0.9,
  });
  await expect(rowButton(1)).toHaveAccessibleName("Downloading (90%)");
  await expect(page.getByText("90%", { exact: true })).toHaveCount(0);

  send({
    type: "audio-download",
    yt_id: "audit0",
    status: "preparing",
    progress: null,
  });
  await expect(page.getByText("Preparing", { exact: true })).toBeVisible();
  await expect(page.getByText("--%", { exact: true })).toBeVisible();
  // Pulsing until the size is known, and nothing to seek in yet.
  await expect(waveform).toHaveAttribute("data-pending", "true");
  await expect(waveform).toBeDisabled();
  await expect(rowButton(0)).toHaveAccessibleName("Preparing download…");

  send({
    type: "audio-download",
    yt_id: "audit0",
    status: "downloading",
    progress: 0.43,
  });
  await expect(page.getByText("43%", { exact: true })).toBeVisible();
  await expect(waveform).toHaveAttribute("data-pending", "false");
  await expect(rowButton(0)).toHaveAccessibleName("Downloading (43%)");

  send({
    type: "audio-download",
    yt_id: "audit0",
    status: "done",
    progress: null,
  });
  await expect(page.getByText("43%", { exact: true })).toHaveCount(0);
  await expect(page.getByText("--:--", { exact: true })).toBeVisible();
  await expect(rowButton(0)).toHaveAccessibleName("Downloaded");
});

test("an evicted track stays shown as not downloaded when its buffered audio plays on", async ({
  page,
}) => {
  const { send, messages } = await openApp(page, {
    audio: "ok",
    audioSeconds: 240,
  });
  await startPlayback(page);
  const button = page.locator(".play-pause-button");
  const rowButton = page.locator('.ag-row[row-index="0"] .audio-cache-button');
  await expect(button).toHaveAccessibleName("Pause");
  send({ type: "audio-download", yt_id: "audit0", status: "done" });
  await expect(rowButton).toHaveAccessibleName("Downloaded");
  await button.click();
  await expect(button).toHaveAccessibleName("Play");
  send({ type: "audio-evicted", yt_ids: ["audit0"] });
  await expect(rowButton).toHaveAccessibleName("Download");
  await button.click();
  await expect(button).toHaveAccessibleName("Pause");
  await expect(button).not.toHaveAttribute("aria-busy", "true");
  await expect(rowButton).toHaveAccessibleName("Download");
  await rowButton.click();
  await expect
    .poll(() => messages.filter((m) => m.type === "download-audio"))
    .toEqual([{ type: "download-audio", yt_id: "audit0" }]);
});

/** Pauses playback at `seconds` (in steps of five) into the track. */
async function pauseAt(page: Page, seconds: number) {
  const button = page.locator(".play-pause-button");
  const slider = page.getByRole("slider", {
    name: "Playback position",
    exact: true,
  });
  await expect(slider).toBeEnabled();
  await button.click();
  await expect(button).toHaveAccessibleName("Play");
  await slider.focus();
  await page.keyboard.press("Home");
  for (let i = 0; i < seconds / 5; i++) await page.keyboard.press("ArrowRight");
  await expect
    .poll(async () => Number(await slider.getAttribute("aria-valuenow")))
    .toBeCloseTo(seconds, 0);
  return slider;
}

test("a paused track's row play button resumes it where it was", async ({
  page,
}) => {
  await openApp(page, { audio: "ok", audioSeconds: 240 });
  await startPlayback(page);
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Pause");
  const slider = await pauseAt(page, 30);
  await page.locator('.ag-row[row-index="0"] .thumbnail-play-button').click();
  await expect(button).toHaveAccessibleName("Pause");
  // Playing on from there, not from the start.
  await expect
    .poll(async () => Number(await slider.getAttribute("aria-valuenow")))
    .toBeGreaterThan(31);
});

test("a search result resumed from the collection plays on in the collection", async ({
  page,
}) => {
  const { audioRequests, holdQueue } = await openApp(page, {
    audio: "ok",
    audioSeconds: 15,
    searchResults: [
      { title: "Result A", artists: ["Artist A"], yt_id: "audit0", bp_id: 1 },
      searchResults[1],
    ],
  });
  await page.getByRole("textbox", { name: /Search query/ }).fill("results");
  await page.keyboard.press("Enter");
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Pause");
  await pauseAt(page, 10);
  await page.getByRole("button", { name: "Exit search", exact: true }).click();
  // The collection's queue arrives only after the track has ended.
  holdQueue(true);
  const before = audioRequests.length;
  const played = (id: string) =>
    audioRequests.slice(before).some((r) => r.startsWith(`GET /audio/${id}?`));
  await page.locator('.ag-row[row-index="0"] .thumbnail-play-button').click();
  await page.waitForTimeout(6500);
  expect(played("bVideo00002")).toBe(false);
  holdQueue(false);
  await expect.poll(() => played("audit1"), { timeout: 10_000 }).toBe(true);
  expect(played("bVideo00002")).toBe(false);
});

test("the background pulses with the playing track's beats", async ({
  page,
}) => {
  // Off by default.
  await page.addInitScript(() => {
    if (localStorage.getItem("stereo_app_settings")) return;
    localStorage.setItem(
      "stereo_app_settings",
      JSON.stringify({
        appearance: "system",
        repoPath: "",
        collectionPath: "",
        shufflePlay: false,
        beatPulse: 50,
      }),
    );
  });
  const { send, messages } = await openApp(page, {
    audio: "ok",
    audioSeconds: 240,
  });
  await startPlayback(page);
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAccessibleName("Pause");
  send({ type: "audio-download", yt_id: "audit0", status: "done" });
  await expect
    .poll(() => messages.some((m) => m.type === "get-waveform"))
    .toBe(true);
  const request = messages.find((m) => m.type === "get-waveform")!;
  send({
    type: "waveform",
    id: request.id,
    yt_id: "audit0",
    peaks: new Array(1000).fill(128),
    // Every half second, at full strength.
    beats: Array.from({ length: 480 }, (_, i) => [i * 500, 255]),
  });
  const background = page.locator(".background-player");
  /** The pulses over a beat and a half, as the background shows them. */
  const pulses = () =>
    background.evaluate(
      (element: HTMLElement) =>
        new Promise<number[]>((resolve) => {
          const values: number[] = [];
          const started = performance.now();
          requestAnimationFrame(function sample() {
            values.push(Number(element.style.getPropertyValue("--beat") || 0));
            if (performance.now() - started < 750)
              requestAnimationFrame(sample);
            else resolve(values);
          });
        }),
    );
  await expect
    .poll(async () => {
      const values = await pulses();
      return Math.max(...values) > 0.5 && Math.min(...values) < 0.2;
    })
    .toBe(true);

  await button.click();
  await expect(button).toHaveAccessibleName("Play");
  expect(Math.max(...(await pulses()))).toBe(0);

  await page.emulateMedia({ reducedMotion: "reduce" });
  await button.click();
  await expect(button).toHaveAccessibleName("Pause");
  expect(Math.max(...(await pulses()))).toBe(0);
});

/**
 * Plays the first track (130 BPM in its metadata) and replies to its waveform
 * request with `tempo`, after calling `before`.
 */
async function playWithTempo(
  page: Page,
  tempo: { bpm: number; steady: boolean },
  before?: (app: Awaited<ReturnType<typeof openApp>>) => void,
) {
  const app = await openApp(page, { audio: "ok", audioSeconds: 240 });
  await startPlayback(page);
  before?.(app);
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName(
    "Pause",
  );
  app.send({ type: "audio-download", yt_id: "audit0", status: "done" });
  await expect
    .poll(() => app.messages.some((m) => m.type === "get-waveform"))
    .toBe(true);
  const request = app.messages.find((m) => m.type === "get-waveform")!;
  app.send({
    type: "waveform",
    id: request.id,
    yt_id: "audit0",
    peaks: new Array(1000).fill(128),
    beats: [],
    tempo,
  });
  return app;
}

test("offers to correct a BPM that deviates from the measured tempo", async ({
  page,
}) => {
  const { messages } = await playWithTempo(page, { bpm: 126.04, steady: true });
  await expect(page.locator(".now-playing-tempo")).toHaveText("126 BPM");
  await expect(
    toastText(page, "Example track 1 plays at 126 BPM, not 130 BPM"),
  ).toBeVisible();
  await page.getByRole("button", { name: "Set to 126" }).click();
  await expect
    .poll(() => messages.filter((m) => m.type === "update-bpm"))
    .toEqual([
      {
        type: "update-bpm",
        yt_id: "audit0",
        bpm: 126,
        collection: "/audit/collection.db",
      },
    ]);
  await expect(toastText(page, "plays at")).toHaveCount(0);
});

test("a BPM suggestion is withdrawn when the collection is switched", async ({
  page,
}) => {
  const app = await playWithTempo(page, { bpm: 126.04, steady: true });
  const toast = toastText(page, "plays at 126 BPM, not 130");
  await expect(toast).toBeVisible();
  app.send({
    type: "collection-info",
    collection: { path: "/audit/second.db", size: app.tracks.length },
  });
  await expect(toast).toHaveCount(0);
  expect(app.messages.filter((m) => m.type === "update-bpm")).toEqual([]);
  // Not dismissed: offered again back in the collection it was checked against.
  expect(
    await page.evaluate(() => localStorage.getItem("stereo-bpm-dismissed")),
  ).toBeNull();
  app.send({ type: "collection-info", collection: app.collection });
  await expect(toast).toBeVisible();
});

test("a BPM suggestion is based on the metadata stored in the collection", async ({
  page,
}) => {
  const { messages } = await playWithTempo(
    page,
    { bpm: 126.04, steady: true },
    // The playing track's metadata, e.g. a search result's, has half its stored BPM.
    (app) =>
      app.send({ type: "track-info", track: { ...app.tracks[0], bpm: 65 } }),
  );
  await expect(
    toastText(page, "Example track 1 plays at 126 BPM, not 130 BPM"),
  ).toBeVisible();
  await page.getByRole("button", { name: "Set to 126" }).click();
  await expect
    .poll(() => messages.filter((m) => m.type === "update-bpm"))
    .toMatchObject([{ yt_id: "audit0", bpm: 126 }]);
});

test("a track gets a BPM suggestion once it is added to the collection", async ({
  page,
}) => {
  const app = await playWithTempo(page, { bpm: 126.04, steady: true }, (app) =>
    app.absent.add("audit0"),
  );
  await expect
    .poll(() => app.messages.some((m) => m.type === "get-collection-track"))
    .toBe(true);
  const toast = toastText(page, "plays at 126 BPM, not 130");
  await page.waitForTimeout(500);
  await expect(toast).toHaveCount(0);
  app.absent.delete("audit0");
  app.send({ type: "collection-info", collection: app.collection });
  await expect(toast).toBeVisible();
});

test("a dismissed BPM suggestion isn't offered again", async ({ page }) => {
  await playWithTempo(page, { bpm: 124.4, steady: true });
  const toast = toastText(page, "plays at 124.4 BPM, not 130");
  await expect(toast).toBeVisible();
  await page.getByRole("button", { name: /dismiss|close/i }).click();
  await expect(toast).toHaveCount(0);
  expect(
    await page.evaluate(() => localStorage.getItem("stereo-bpm-dismissed")),
  ).toBe(JSON.stringify(["audit0:124"]));
});

test("half time isn't taken for wrong metadata", async ({ page }) => {
  await playWithTempo(page, { bpm: 65, steady: true });
  // Shown at the metadata's octave.
  await expect(page.locator(".now-playing-tempo")).toHaveText("130 BPM");
  await page.waitForTimeout(500);
  await expect(toastText(page, "plays at")).toHaveCount(0);
});

test("a varying tempo is shown as approximate and not suggested", async ({
  page,
}) => {
  await playWithTempo(page, { bpm: 126.3, steady: false });
  await expect(page.locator(".now-playing-tempo")).toHaveText("~126 BPM");
  await page.waitForTimeout(500);
  await expect(toastText(page, "plays at")).toHaveCount(0);
});

test("a track without a waveform gets one once its audio is downloaded again", async ({
  page,
}) => {
  const { send, messages } = await openApp(page);
  const requests = () => messages.filter((m) => m.type === "get-waveform");
  const reply = (peaks: number[] | null) => {
    const request = requests().at(-1)!;
    send({ type: "waveform", id: request.id, yt_id: "audit0", peaks });
  };
  // Bars of the whole waveform, which start at the top only at full loudness.
  const bars = page.locator(".waveform .waveform-unplayed");

  // E.g. evicted between the client learning it's downloaded and asking.
  send({ type: "audio-cached", yt_ids: ["audit0"] });
  await expect.poll(() => requests().length).toBe(1);
  reply(null);
  send({ type: "audio-evicted", yt_ids: ["audit0"] });
  send({ type: "audio-download", yt_id: "audit0", status: "done" });
  await expect.poll(() => requests().length).toBe(2);
  reply(new Array(1000).fill(255));
  await expect(bars).toHaveAttribute("d", /^M0 0\.0h/);
});

test("the play button shows that playback is loading and can cancel it", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page);
  await startPlayback(page);
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/audit0?key=test-key");
  const button = page.locator(".play-pause-button");
  await expect(button).toHaveAttribute("aria-busy", "true");
  await expect(button).toHaveAccessibleName("Pause");
  // Nothing to seek in before the duration is known.
  await expect(
    page.getByRole("slider", { name: "Playback position", exact: true }),
  ).toBeDisabled();
  await expect(page.getByText("--:--", { exact: true })).toBeVisible();
  await button.click();
  await expect(button).not.toHaveAttribute("aria-busy", "true");
  await expect(button).toHaveAccessibleName("Play");
});

test("media session offers track skipping rather than ±10s seeking", async ({
  page,
}) => {
  // iOS shows either seek or track buttons on the lock screen. It ignores
  // handlers registered before the audio is its "Now Playing" item and then
  // falls back to seek buttons, so they're registered again once a track plays.
  await page.addInitScript(() => {
    const handlers = new Map<string, unknown>();
    const calls: string[] = [];
    Reflect.set(window, "__mediaSessionHandlers", handlers);
    Reflect.set(window, "__mediaSessionCalls", calls);
    const set = navigator.mediaSession.setActionHandler.bind(
      navigator.mediaSession,
    );
    navigator.mediaSession.setActionHandler = (action, handler) => {
      calls.push(`${action} ${handler ? "set" : "cleared"}`);
      if (handler) handlers.set(action, handler);
      else handlers.delete(action);
      set(action, handler);
    };
    // Marks when the app's audio element starts playing (listening before the app does).
    const NativeAudio = window.Audio;
    window.Audio = function (src?: string) {
      const audio = new NativeAudio(src);
      audio.addEventListener("playing", () => calls.push("playing"));
      return audio;
    } as unknown as typeof Audio;
  });
  await openApp(page, { audio: "ok", audioSeconds: 240 });
  await startPlayback(page);
  const calls = () =>
    page.evaluate((): string[] => Reflect.get(window, "__mediaSessionCalls"));
  await expect.poll(calls).toContain("playing");
  const actions = () =>
    page.evaluate(() =>
      [...Reflect.get(window, "__mediaSessionHandlers").keys()].sort(),
    );
  expect(await actions()).toEqual([
    "nexttrack",
    "pause",
    "play",
    "previoustrack",
    "seekto",
  ]);
  const all = await calls();
  const sincePlaying = all.slice(all.lastIndexOf("playing") + 1);
  expect(sincePlaying).toEqual(
    expect.arrayContaining([
      "nexttrack set",
      "previoustrack set",
      "seekbackward cleared",
      "seekforward cleared",
    ]),
  );
});

test("quick playlist edits each change only their own field", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  send({
    type: "playlists",
    playlists: [
      {
        id: "p1",
        name: "Warmup",
        collection: "/audit/collection.db",
        filter_model: {},
        sort_model: [],
        limit: null,
        spotify: null,
        youtube: null,
        updated_at: 1,
        spotify_status: null,
        youtube_status: null,
      },
    ],
  });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitem", { name: /Manage playlists/ }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Name").fill("Peak time");
  // The mock never answers, as if the rename's reply hadn't arrived yet.
  await dialog.getByRole("switch", { name: "Export to Spotify" }).click();
  await expect
    .poll(() => messages.filter((m) => m.type === "edit-playlist"))
    .toEqual([
      {
        type: "edit-playlist",
        playlist_id: "p1",
        edit: { kind: "rename", name: "Peak time" },
      },
      {
        type: "edit-playlist",
        playlist_id: "p1",
        edit: {
          kind: "set-export",
          service: "spotify",
          target: { auto_sync: true },
        },
      },
    ]);
  expect(messages.some((m) => m.type === "save-playlist")).toBe(false);
});

const pairingCode = "0123456789abcdef0123456789abcdef";

/** Records the subprotocols each `/ws` connection offers (call after `routeWebSocket`). */
async function recordWsProtocols(page: Page) {
  await page.addInitScript(() => {
    const offered: (string | string[] | null)[] = [];
    Object.assign(window, { offeredWsProtocols: offered });
    window.WebSocket = class extends window.WebSocket {
      constructor(url: string | URL, protocols?: string | string[]) {
        super(url, protocols);
        if (new URL(url).pathname === "/ws") offered.push(protocols ?? null);
      }
    };
  });
  return () =>
    page.evaluate(
      () =>
        (window as unknown as { offeredWsProtocols: unknown })
          .offeredWsProtocols,
    );
}

test("a pairing code survives a failed connection and is traded for the token", async ({
  page,
}) => {
  const sockets: WebSocketRoute[] = [];
  await page.routeWebSocket("**/ws", (ws) => {
    sockets.push(ws);
    // The first attempt fails as an unreachable backend would, before redeeming the code.
    if (sockets.length === 1) return void ws.close({ code: 1011 });
    ws.send(
      JSON.stringify([
        { type: "backend-info", version: "test", home_dir: "/audit" },
        { type: "auth-token", token: "tailnet-token" },
        { type: "repos", repos: [] },
      ]),
    );
  });
  const offered = await recordWsProtocols(page);
  await page.goto(`/#stereo-pair=${pairingCode}`);
  const pair = [`stereo.pair.${pairingCode}`];
  await expect.poll(offered, { timeout: 10_000 }).toEqual([pair, pair]);
  await expect
    .poll(() => page.evaluate(() => localStorage.getItem("stereo-ws-token")))
    .toBe("tailnet-token");
  // Paired: later connections offer the token instead.
  await sockets[1].close();
  const auth = `stereo.auth.${Buffer.from("tailnet-token").toString("hex")}`;
  await expect.poll(offered, { timeout: 10_000 }).toEqual([pair, pair, [auth]]);
  await expect(page.getByText(/That code didn't work/)).toHaveCount(0);
});

test(
  "a rejected pairing code is explained and not offered again",
  {
    tag: "@webkit",
  },
  async ({ page }) => {
    let attempts = 0;
    await page.routeWebSocket("**/ws", (ws) => {
      // The code is turned down, and then the page, without one.
      if (attempts++ === 0)
        ws.close({ code: 4401, reason: "Invalid or expired pairing code" });
      else ws.close({ code: 4402, reason: "Sign-in required" });
    });
    const offered = await recordWsProtocols(page);
    await page.goto(`/#stereo-pair=${pairingCode}`);
    await expect(page.getByText(/That code didn't work/).first()).toBeVisible();
    await expect(
      page.getByRole("textbox", { name: "Sign-in code" }),
    ).toBeVisible();
    // Reconnects keep going, without the code, and keep the explanation.
    await expect
      .poll(async () => ((await offered()) as unknown[]).slice(0, 3), {
        timeout: 10_000,
      })
      .toEqual([[`stereo.pair.${pairingCode}`], null, null]);
    await expect(page.getByText(/That code didn't work/).first()).toBeVisible();
    await expect(toastText(page, /Can't reach Stereo/)).toHaveCount(0);
  },
);

test(
  "a page without a sign-in asks for a code and trades it for the token",
  {
    tag: "@webkit",
  },
  async ({ page }) => {
    const sockets: WebSocketRoute[] = [];
    await page.routeWebSocket("**/ws", (ws) => {
      sockets.push(ws);
      if (sockets.length === 1)
        return void ws.close({ code: 4402, reason: "Sign-in required" });
      ws.send(
        JSON.stringify([
          { type: "backend-info", version: "test", home_dir: "/audit" },
          { type: "auth-token", token: "tailnet-token" },
          { type: "repos", repos: [] },
        ]),
      );
    });
    const offered = await recordWsProtocols(page);
    await page.goto("/");
    const input = page.getByRole("textbox", { name: "Sign-in code" });
    const signIn = page.getByRole("button", { name: "Sign in", exact: true });
    await input.fill("abcde-fgh");
    await expect(signIn).toBeDisabled();
    // Typed in lower case, with a separator and with an O and an I for 0 and 1.
    await input.fill("abcde-fghoi");
    await expect(signIn).toBeEnabled();
    // A pasted sign-in link gives its code.
    await input.fill("https://stereo.example.ts.net/#stereo-pair=ABCDEFGH01");
    await signIn.click();
    await expect
      .poll(offered, { timeout: 10_000 })
      .toEqual([null, ["stereo.pair.ABCDEFGH01"]]);
    await expect(input).toHaveCount(0);
    await expect
      .poll(() => page.evaluate(() => localStorage.getItem("stereo-ws-token")))
      .toBe("tailnet-token");
    await expect(toastText(page, /Can't reach Stereo/)).toHaveCount(0);
  },
);

test("a rejected saved token is forgotten and explained", async ({ page }) => {
  await page.addInitScript(() => {
    if (!sessionStorage.getItem("seeded")) {
      sessionStorage.setItem("seeded", "1");
      localStorage.setItem("stereo-ws-token", "old-token");
    }
  });
  await page.routeWebSocket("**/ws", (ws) => {
    ws.close({ code: 4403, reason: "Invalid token" });
  });
  const offered = await recordWsProtocols(page);
  await page.goto("/");
  await expect(toastText(page, /Saved sign-in no longer valid/)).toBeVisible();
  expect(
    await page.evaluate(() => localStorage.getItem("stereo-ws-token")),
  ).toBeNull();
  // Reconnects keep going, without the token.
  const auth = `stereo.auth.${Buffer.from("old-token").toString("hex")}`;
  await expect
    .poll(async () => ((await offered()) as unknown[]).slice(0, 2), {
      timeout: 10_000,
    })
    .toEqual([[auth], null]);
});

test("the Tailnet menu shows the code to type and replaces it on request", async ({
  page,
}) => {
  const { send } = await openApp(page);
  send({
    type: "tailscale",
    status: { state: "serving", url: "https://stereo.example.ts.net" },
  });
  await page.getByRole("button", { name: "Tailnet", exact: true }).click();
  const code = page.getByLabel("Sign-in code");
  await expect(code).toHaveText(/^ABCDE-FGH\d\d$/);
  const first = await code.textContent();
  // A scan uses the code up, which the menu can't tell.
  await page.getByRole("button", { name: "Get a new code" }).click();
  await expect(code).not.toHaveText(first!);
  await expect(code).toHaveText(/^ABCDE-FGH\d\d$/);
  // Past the backend's limit of pending codes, the menu says why.
  for (let i = 0; i < 16; i++) {
    await page.getByRole("button", { name: "Get a new code" }).click();
  }
  await expect(
    page.getByText(/Could not create a sign-in code: too many pending/),
  ).toBeVisible();
});

test("losing the sign-in while search results show asks for a code", async ({
  page,
}) => {
  const { disconnect } = await openApp(page, { searchResults });
  await showSearchResults(page);
  // The saved token is rejected (and forgotten), and the next attempt has none.
  let attempts = 0;
  await page.routeWebSocket("**/ws", (ws) => {
    if (attempts++ === 0) ws.close({ code: 4403, reason: "Invalid token" });
    else ws.close({ code: 4402, reason: "Sign-in required" });
  });
  await disconnect();
  await expect(page.getByRole("textbox", { name: "Sign-in code" })).toBeVisible(
    { timeout: 10_000 },
  );
  await expect(
    page.getByRole("button", { name: "Play Result D", exact: true }),
  ).toHaveCount(0);
});

const searchResults = [
  { title: "Result A", artists: ["Artist A"], yt_id: "aVideo00001", bp_id: 1 },
  { title: "Result B", artists: ["Artist B"], yt_id: "bVideo00002", bp_id: 2 },
  { title: "Result C", artists: ["Artist C"], yt_id: "cVideo00003", bp_id: 3 },
  { title: "Result D", artists: ["Artist D"], yt_id: "dVideo00004", bp_id: 4 },
];

/** Searches, and waits for the results above. */
async function showSearchResults(page: Page) {
  await page.getByRole("textbox", { name: /Search query/ }).fill("results");
  await page.keyboard.press("Enter");
  await expect(
    page.getByRole("button", { name: "Play Result D", exact: true }),
  ).toBeVisible();
}

/** Changes a search result's video to a pasted link's. */
async function changeResultVideo(page: Page, title: string, yt_id: string) {
  await page
    .getByRole("button", { name: `Options for ${title}`, exact: true })
    .click();
  await page
    .getByRole("menuitem", { name: "Change YouTube video…", exact: true })
    .click();
  const dialog = page.getByRole("dialog", { name: "Change YouTube video" });
  await dialog
    .getByRole("searchbox", { name: "Search YouTube or paste a video link" })
    .fill(`https://www.youtube.com/watch?v=${yt_id}`);
  await page.keyboard.press("Enter");
  const use = dialog.getByRole("button", { name: "Use this video" });
  await expect(use).toBeEnabled();
  await use.click();
  await expect(dialog).toHaveCount(0);
}

const similarToResultB = {
  bVideo00002: [
    {
      yt_id: "otherVideo1",
      title: "Result B",
      mix_name: "Extended Mix",
      artists: ["Artist B"],
      bpm: 124,
      key: "8A",
      // Out of the five-star scale, which mustn't break the grid.
      rating: -1,
    },
  ],
};
const similarLabel = "A similar track is in the collection";

test("a search result warns of similar tracks in the collection", async ({
  page,
}) => {
  const { messages, collection } = await openApp(page, {
    searchResults,
    similarTracks: similarToResultB,
  });
  await showSearchResults(page);
  await expect
    .poll(() => messages.find((m) => m.type === "find-similar-tracks"))
    .toMatchObject({
      collection: collection.path,
      tracks: expect.arrayContaining([
        expect.objectContaining({
          yt_id: "bVideo00002",
          title: "Result B",
          artists: ["Artist B"],
          bp_id: 2,
        }),
      ]),
    });
  const warnings = page.getByRole("button", {
    name: similarLabel,
    exact: true,
  });
  await expect(warnings).toHaveCount(1);
  const row = page.locator(".ag-row", { has: warnings });
  await expect(
    row.getByRole("button", { name: "Play Result B", exact: true }),
  ).toBeVisible();
  await warnings.hover();
  const card = page.getByRole("dialog", { name: similarLabel });
  await expect(card).toContainText("Artist B – Result B");
  await expect(card).toContainText("Extended Mix · 124 BPM · 8A");
  // Adding stays possible.
  await expect(
    row.getByRole("button", { name: "Add to collection", exact: true }),
  ).toBeVisible();
});

test("a search result warns that its video may be another version", async ({
  page,
}) => {
  const versionLabel = "This video may not be the Extended Mix";
  await openApp(page, {
    searchResults: [
      {
        ...searchResults[0],
        mix_name: "Extended Mix",
        version_unconfirmed: true,
      },
      { ...searchResults[1], version_unconfirmed: true },
      ...searchResults.slice(2),
    ],
    similarTracks: similarToResultB,
  });
  await showSearchResults(page);
  const warning = page.getByRole("button", {
    name: versionLabel,
    exact: true,
  });
  await expect(warning).toHaveCount(1);
  await warning.hover();
  await expect(page.getByRole("dialog", { name: versionLabel })).toContainText(
    "Change the video if you find the right one.",
  );
  // One icon for both warnings.
  const rowB = page.locator(".ag-row", {
    has: page.getByRole("button", { name: "Play Result B", exact: true }),
  });
  await expect(
    rowB.getByRole("button", {
      name: `This video may be another version. ${similarLabel}`,
      exact: true,
    }),
  ).toHaveCount(1);
  // A video the user picked is the one they want.
  await changeResultVideo(page, "Result A", "aVideo99999");
  await expect(warning).toHaveCount(0);
});

test("Tab reaches a search result's similar-tracks warning", async ({
  page,
}) => {
  await openApp(page, { searchResults, similarTracks: similarToResultB });
  await showSearchResults(page);
  const warning = page.getByRole("button", {
    name: similarLabel,
    exact: true,
  });
  await expect(warning).toBeVisible();
  const row = page.locator(".ag-row", { has: warning });
  await row.locator('.ag-cell[col-id="title"]').click();
  // Back to the controls cell, then through its buttons.
  await page.keyboard.press("Shift+Tab");
  for (let i = 0; i < 8; i++) {
    if (await warning.evaluate((el) => el === document.activeElement)) break;
    await page.keyboard.press("Tab");
  }
  await expect(warning).toBeFocused();
  await expect(page.getByRole("dialog", { name: similarLabel })).toContainText(
    "Artist B – Result B",
  );
  // On from the last button to the next cell.
  await page.keyboard.press("Tab");
  await expect(row.locator('.ag-cell[col-id="title"]')).toBeFocused();
});

test("similar-tracks warnings go with the collection they were found in", async ({
  page,
}) => {
  const app = await openApp(page, {
    searchResults,
    similarTracks: similarToResultB,
  });
  await showSearchResults(page);
  const warning = page.getByRole("button", {
    name: similarLabel,
    exact: true,
  });
  await expect(warning).toBeVisible();
  app.send({
    type: "collection-info",
    error_message: "Could not open this collection",
  });
  await expect(warning).toHaveCount(0);
  app.send({ type: "collection-info", collection: app.collection });
  await expect(warning).toBeVisible();
  // Another collection's lookup finds nothing (the mock's, like the backend's, for a
  // collection that isn't open), and the warning doesn't stay meanwhile.
  app.send({
    type: "collection-info",
    collection: { path: "/audit/second.db", size: 1 },
  });
  await expect(warning).toHaveCount(0);
});

test("changing a search result's video leaves results sharing its old video alone", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page, {
    audio: "ok",
    searchResults,
  });
  await showSearchResults(page);
  await changeResultVideo(page, "Result A", "bVideo00002");
  await changeResultVideo(page, "Result B", "newVideo001");
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/bVideo00002?key=test-key");
  await page
    .getByRole("button", { name: "Play Result B", exact: true })
    .click();
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/newVideo001?key=test-key");
});

test("a queue of search results plays a result's changed video", async ({
  page,
}) => {
  const { audioRequests, messages } = await openApp(page, {
    audio: "hold",
    searchResults,
  });
  await showSearchResults(page);
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/aVideo00001?key=test-key");
  const latest = () => audioQueues(messages).at(-1);
  await expect
    .poll(latest)
    .toEqual(["aVideo00001", "bVideo00002", "cVideo00003"]);
  await changeResultVideo(page, "Result B", "newVideo001");
  await expect
    .poll(latest)
    .toEqual(["aVideo00001", "newVideo001", "cVideo00003"]);
  await page
    .getByRole("button", { name: "Skip to next track", exact: true })
    .click();
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/newVideo001?key=test-key");
  expect(audioRequests).not.toContain("GET /audio/bVideo00002?key=test-key");
});

test("changing the playing search result's video keeps its place in the queue", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page, {
    audio: "ok",
    audioSeconds: 30,
    searchResults,
  });
  await showSearchResults(page);
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  await expect(page.locator(".play-pause-button")).toHaveAccessibleName(
    "Pause",
  );
  await changeResultVideo(page, "Result A", "newVideo001");
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/newVideo001?key=test-key");
  await page
    .getByRole("button", { name: "Skip to next track", exact: true })
    .click();
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/bVideo00002?key=test-key");
});

test("the header and toolbar's frosted glass leaves solid buttons alone", async ({
  page,
}) => {
  await openApp(page, { searchResults });
  await showSearchResults(page);
  const glass = (name: string | RegExp) =>
    page
      .getByRole("button", { name, exact: typeof name === "string" })
      .evaluate((el) => getComputedStyle(el).backdropFilter);
  expect(await glass("Settings")).toBe("blur(8px)");
  expect(await glass(/^Add selected/)).toBe("none");
});

test("changing a selected search result's video keeps it selected", async ({
  page,
}) => {
  const { messages } = await openApp(page, { searchResults });
  await showSearchResults(page);
  const rowA = page.locator(".ag-row", {
    has: page.getByRole("button", { name: "Play Result A", exact: true }),
  });
  await rowA.getByRole("checkbox").first().check();
  await expect(
    page.getByRole("button", { name: "Add selected (1)", exact: true }),
  ).toBeEnabled();
  await changeResultVideo(page, "Result A", "newVideo001");
  // Past the grid's row animations, which would drop a replaced row.
  await page.waitForTimeout(600);
  await expect(rowA.getByRole("checkbox").first()).toBeChecked();
  const add = page.getByRole("button", {
    name: "Add selected (1)",
    exact: true,
  });
  await expect(add).toBeEnabled();
  await add.click();
  await expect
    .poll(() =>
      messages
        .filter((m) => m.type === "add-tracks")
        .flatMap((m) => (m.tracks as { yt_id: string }[]).map((t) => t.yt_id)),
    )
    .toEqual(["newVideo001"]);
});

test("a queue of search results sharing a video plays through to its end", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page, {
    audio: "hold",
    searchResults,
  });
  await showSearchResults(page);
  // The queue's videos: a, b, a, d.
  await changeResultVideo(page, "Result C", "aVideo00001");
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  const next = page.getByRole("button", {
    name: "Skip to next track",
    exact: true,
  });
  const playing = page.locator(".grid .progress-bar");
  for (const title of ["Result B", "Result C", "Result D"]) {
    await next.click();
    await expect(playing).toHaveCount(1);
    await expect(playing).toContainText(title);
  }
  await expect
    .poll(() => audioRequests)
    .toContain("GET /audio/dVideo00004?key=test-key");
  await page
    .getByRole("button", { name: "Skip to previous track", exact: true })
    .click();
  await expect(playing).toContainText("Result C");
});

test("changing a result's video leaves another result playing the same video alone", async ({
  page,
}) => {
  const { audioRequests } = await openApp(page, {
    audio: "hold",
    searchResults,
  });
  await showSearchResults(page);
  await changeResultVideo(page, "Result C", "aVideo00001");
  // Result C plays, from a queue whose first entry, Result A, has the same video.
  await page
    .getByRole("button", { name: "Play Result A", exact: true })
    .click();
  const next = page.getByRole("button", {
    name: "Skip to next track",
    exact: true,
  });
  await next.click();
  await next.click();
  const playing = page.locator(".grid .progress-bar");
  await expect(playing).toHaveCount(1);
  await expect(playing).toContainText("Result C");
  await changeResultVideo(page, "Result A", "newVideo001");
  await expect(playing).toHaveCount(1);
  await expect(playing).toContainText("Result C");
  expect(audioRequests).not.toContain("GET /audio/newVideo001?key=test-key");
});

test("search sources are alphabetical and reset to the defaults", async ({
  page,
}) => {
  await openApp(page);
  await page.getByRole("button", { name: "Search options" }).click();
  const sources = page.getByRole("menuitemcheckbox");
  await expect(sources).toHaveText([
    "Apple Music",
    "Beatport",
    "SoundCloud",
    "Spotify",
    "Traxsource",
    "Volumo",
  ]);
  const reset = page.getByRole("menuitem", { name: "Reset to defaults" });
  await expect(reset).toHaveAttribute("aria-disabled", "true");

  await page.getByRole("menuitemcheckbox", { name: "Beatport" }).click();
  await page.getByRole("menuitemcheckbox", { name: "Spotify" }).click();
  await expect(reset).not.toHaveAttribute("aria-disabled", "true");
  await reset.click();
  await expect(reset).toHaveAttribute("aria-disabled", "true");
  for (const [name, checked] of [
    ["Apple Music", false],
    ["Beatport", true],
    ["SoundCloud", false],
    ["Spotify", false],
    ["Traxsource", true],
    ["Volumo", true],
  ] as const) {
    await expect(page.getByRole("menuitemcheckbox", { name })).toHaveAttribute(
      "aria-checked",
      `${checked}`,
    );
  }
});

test("search options persist across reloads", async ({ page }) => {
  await openApp(page);
  const options = page.getByRole("button", { name: "Search options" });
  await options.click();
  await page.getByRole("menuitemradio", { name: "25", exact: true }).click();
  await page.getByRole("menuitemcheckbox", { name: "Volumo" }).click();
  await page.getByRole("menuitemcheckbox", { name: "Spotify" }).click();
  await page.keyboard.press("Escape");

  await page.reload();
  await options.click();
  await expect(
    page.getByRole("menuitemradio", { name: "25", exact: true }),
  ).toHaveAttribute("aria-checked", "true");
  for (const [name, checked] of [
    ["Beatport", true],
    ["Spotify", true],
    ["Traxsource", true],
    ["Volumo", false],
  ] as const) {
    await expect(page.getByRole("menuitemcheckbox", { name })).toHaveAttribute(
      "aria-checked",
      `${checked}`,
    );
  }
});

test("invalid stored search options fall back to the defaults", async ({
  page,
}) => {
  await page.addInitScript(() => {
    localStorage.setItem("stereo_search_limit", "7");
    localStorage.setItem("stereo_search_sources", '["napster","shazam"]');
  });
  await openApp(page);
  await page.getByRole("button", { name: "Search options" }).click();
  await expect(
    page.getByRole("menuitemradio", { name: "100", exact: true }),
  ).toHaveAttribute("aria-checked", "true");
  await expect(
    page.getByRole("menuitem", { name: "Reset to defaults" }),
  ).toHaveAttribute("aria-disabled", "true");
});

test("malformed stored search options are replaced on the next change", async ({
  page,
}) => {
  await page.addInitScript(() => {
    if (sessionStorage.getItem("seeded")) return;
    sessionStorage.setItem("seeded", "1");
    localStorage.setItem("stereo_search_limit", "malformed");
    localStorage.setItem("stereo_search_sources", "[");
  });
  await openApp(page);
  const options = page.getByRole("button", { name: "Search options" });
  await options.click();
  const limit = page.getByRole("menuitemradio", { name: "25", exact: true });
  const spotify = page.getByRole("menuitemcheckbox", { name: "Spotify" });
  await expect(
    page.getByRole("menuitem", { name: "Reset to defaults" }),
  ).toHaveAttribute("aria-disabled", "true");
  await limit.click();
  await spotify.click();
  await page.keyboard.press("Escape");

  await page.reload();
  await options.click();
  await expect(limit).toHaveAttribute("aria-checked", "true");
  await expect(spotify).toHaveAttribute("aria-checked", "true");
});

test("label searches explain that Spotify can't search by label", async ({
  page,
}) => {
  await openApp(page);
  const options = page.getByRole("button", { name: "Search options" });
  await options.click();
  for (const source of ["Beatport", "Volumo", "Traxsource", "Spotify"]) {
    await page.getByRole("menuitemcheckbox", { name: source }).click();
  }
  await page.keyboard.press("Escape");
  await page.getByRole("textbox", { name: /Search query/ }).fill("Defected");
  const search = page.getByRole("button", { name: "Search", exact: true });
  await expect(search).toBeEnabled();

  await page.getByRole("combobox", { name: "Search kind" }).click();
  await page.getByRole("option", { name: "Label", exact: true }).click();
  await expect(
    page.getByText(/Spotify and Apple Music can't search by label/).first(),
  ).toBeVisible();
  await expect(search).toBeDisabled();
  await options.click();
  const spotify = page.getByRole("menuitemcheckbox", { name: /Spotify/ });
  await expect(spotify).toHaveAttribute("aria-disabled", "true");
  await expect(spotify).toContainText("Can't search by label");
});

/** Opens the collection menu, downloads the open collection and answers with the
 * token `fixture-server.ts` serves. */
async function prepareDownload(
  page: Page,
  { messages, send }: Awaited<ReturnType<typeof openApp>>,
) {
  await page
    .locator(".collection-controls")
    .getByRole("button")
    .first()
    .click();
  await page.getByRole("menuitem", { name: "Download collection.db" }).click();
  const requests = () =>
    messages.filter(
      (message) => message.type === "prepare-collection-download",
    );
  await expect
    .poll(requests)
    .toEqual([expect.objectContaining({ collection: "/audit/collection.db" })]);
  send({ type: "collection-download", id: requests()[0].id, token: "fixture" });
}

test("the collection menu downloads the collection file @webkit", async ({
  page,
}) => {
  const app = await openApp(page);
  const download = page.waitForEvent("download");
  await prepareDownload(page, app);
  const file = await download;
  expect(await file.failure()).toBeNull();
  expect(file.suggestedFilename().normalize()).toBe("Tänze.db");
  const path = await file.path();
  expect(readFileSync(path, "utf8")).toBe(collectionFixture);
});

test("the desktop app offers a collection download as a link @webkit", async ({
  page,
}) => {
  await page.addInitScript(() => {
    (window as { __STEREO_DESKTOP__?: boolean }).__STEREO_DESKTOP__ = true;
  });
  const app = await openApp(page);
  await prepareDownload(page, app);
  const dialog = page.getByRole("dialog", { name: "Download Collection" });
  // Opened by the click, not from script once the reply arrives, so WebKitGTK
  // doesn't block it as a popup; the app opens it in the browser.
  const link = dialog.getByRole("link", { name: "Download" });
  await expect(link).toHaveAttribute("href", "/collection-download/fixture");
  await expect(link).toHaveAttribute("target", "_blank");
  const request = page
    .context()
    .waitForEvent("request", (r) =>
      r.url().endsWith("/collection-download/fixture"),
    );
  const popup = page.waitForEvent("popup");
  await link.click();
  await popup;
  await request;
  await expect(dialog).toHaveCount(0);
});

/** Opens the collection menu's import dialog and picks `Warm-up sets.db`. */
async function pickCollectionFile(page: Page) {
  await page
    .locator(".collection-controls")
    .getByRole("button")
    .first()
    .click();
  await page.getByRole("menuitem", { name: "Import collection file…" }).click();
  const dialog = page.getByRole("dialog", { name: "Import Collection" });
  await expect(dialog.getByRole("button", { name: "Import" })).toBeDisabled();
  await dialog.locator('input[type="file"]').setInputFiles({
    name: "Warm-up sets.db",
    mimeType: "application/octet-stream",
    buffer: Buffer.from(importedFile),
  });
  return dialog;
}

const importedFile = "SQLite format 3\0";

test("the collection menu imports a collection file as is @webkit", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  const imports = () => messages.filter((m) => m.type === "import-collection");
  const dialog = await pickCollectionFile(page);
  const name = dialog.getByRole("textbox", { name: "Collection name" });
  await expect(name).toHaveValue("Warm-up sets");
  await name.fill("warmup");

  // The Enter that commits an input method editor's text doesn't import.
  await name.dispatchEvent("keydown", composingEnter);
  await page.waitForTimeout(200);
  expect(imports()).toEqual([]);

  // Into the repository selected, and the dialog waits for the backend.
  await name.press("Enter");
  await expect.poll(imports).toEqual([
    {
      type: "import-collection",
      id: expect.any(Number),
      repo: "/audit",
      name: "warmup",
      data: Buffer.from(importedFile).toString("base64"),
    },
  ]);
  const first = imports()[0] as { id: number };

  // A refusal keeps the file and name, saying why.
  send({ type: "error-reply", id: first.id, message: "Not a collection" });
  // Shown by the file input and announced by the dialog's live region.
  await expect(dialog.getByText("Not a collection").first()).toBeVisible();
  await expect(name).toHaveValue("warmup");

  await dialog.getByRole("button", { name: "Import" }).click();
  await expect.poll(() => imports().length).toBe(2);
  await expect(dialog).toBeVisible();
  const second = imports()[1] as { id: number };
  send({
    type: "collection-imported",
    id: second.id,
    path: "/audit/warmup.db",
  });
  await expect(dialog).toHaveCount(0);
});

const warmup = {
  id: "p1",
  name: "Warmup",
  collection: "/audit/collection.db",
  filter_model: {
    title: { filterType: "text", type: "contains", filter: "nothing" },
  },
  sort_model: [{ colId: "title", sort: "asc" }],
  limit: null,
  spotify: null,
  youtube: null,
  updated_at: 1,
  spotify_status: null,
  youtube_status: null,
};

const otherCollection = "/audit/Other.db";
const collectionMenu = (page: Page) =>
  page.locator(".collection-controls").getByRole("button").first();
const titleColumn = (page: Page) =>
  page.locator('.ag-header-cell[col-id="title"]');

async function expectFilteredView(page: Page) {
  await expect(titleColumn(page)).toHaveAttribute("aria-sort", "ascending");
  await expect(
    page.getByRole("heading", { name: "No tracks match these filters" }),
  ).toBeVisible();
}

async function expectDefaultView(page: Page) {
  await expect(
    page.getByRole("button", { name: "Playlists", exact: true }),
  ).toBeVisible();
  await expect(titleColumn(page)).toHaveAttribute("aria-sort", "none");
  await expect(
    page.locator('.ag-header-cell[col-id="release_date"]'),
  ).toHaveAttribute("aria-sort", "descending");
  await expect(
    page.getByRole("gridcell", { name: "Example track 1", exact: true }),
  ).toBeVisible();
}

async function openWarmup(page: Page, extraCollections = [otherCollection]) {
  const app = await openApp(page, { extraCollections });
  app.send({ type: "playlists", playlists: [warmup] });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
  await expectFilteredView(page);
  return app;
}

async function filterAndSwitchCollection(page: Page) {
  await titleColumn(page).locator(".ag-header-cell-filter-button").click();
  await page
    .getByRole("textbox", { name: "Title Filter Value", exact: true })
    .fill("nothing");
  await page.keyboard.press("Escape");
  await expectFilteredView(page);
  await collectionMenu(page).click();
  await page.getByRole("menuitemradio", { name: "Other" }).click();
  await expect(collectionMenu(page)).toHaveText("Other");
}

test("retrying Git sync reopens the same collection with its playlist", async ({
  page,
}) => {
  const { send, messages, collection } = await openWarmup(page);
  send({
    type: "git-sync-status",
    state: "conflict-requires-attention",
    message: "Retry to reconcile changes",
    retryable: true,
  });
  await page.getByRole("button", { name: "Sync conflict: Retry sync" }).click();
  await expect
    .poll(() => messages.some((m) => m.type === "retry-git-sync"))
    .toBe(true);
  // activate_repo closed the database. The session needs set-collection
  // again even if the same path is still in the updated list.
  const before = messages.length;
  send([
    {
      type: "git-sync-status",
      state: "synced",
      message: "Synchronized",
      retryable: false,
    },
    { type: "collections", collections: [collection] },
    { type: "git-remote", url: null },
    { type: "playlists", playlists: [warmup] },
  ]);
  await expect
    .poll(
      () =>
        messages.slice(before).find((m) => m.type === "set-collection")?.path,
    )
    .toBe(collection.path);
  await expect(
    page.getByRole("button", { name: "Warmup", exact: true }),
  ).toBeVisible();
  await expectFilteredView(page);
});

test("a repo switch clears the old playlist view when both lists arrive together", async ({
  page,
}) => {
  const { send, messages, collection } = await openWarmup(page);
  send({
    type: "repos",
    repos: [
      { path: "/audit", remote: null },
      { path: "/sets", remote: null },
    ],
  });
  await collectionMenu(page).click();
  await page.getByRole("menuitemradio", { name: /^sets/ }).click();
  await expect
    .poll(() =>
      messages.some((m) => m.type === "set-repo" && m.path === "/sets"),
    )
    .toBe(true);
  send([
    {
      type: "collections",
      collections: [{ ...collection, path: "/sets/Dance.db" }],
    },
    { type: "git-remote", url: null },
    { type: "playlists", playlists: [] },
  ]);
  await expect(collectionMenu(page)).toHaveText("Dance");
  await expectDefaultView(page);
});

test("deleting the last collection leaves its playlist", async ({ page }) => {
  const { send, collection } = await openWarmup(page, []);
  send([
    { type: "collections", collections: [] },
    { type: "collection-info", collection: null },
  ]);
  await expect(
    page.getByRole("heading", { name: "Create your first collection" }),
  ).toBeVisible();
  // A new collection can reuse the deleted one's path.
  send([
    { type: "collections", collections: [collection] },
    { type: "collection-info", collection },
  ]);
  await expectDefaultView(page);
});

test("selecting the open collection keeps its playlist and view", async ({
  page,
}) => {
  await openWarmup(page);
  await collectionMenu(page).click();
  await page
    .getByRole("menuitemradio", { name: "collection", exact: true })
    .click();
  await expect(
    page.getByRole("button", { name: "Warmup", exact: true }),
  ).toBeVisible();
  await expectFilteredView(page);
});

test("switching collections leaves a modified playlist and resets its view", async ({
  page,
}) => {
  const { send } = await openApp(page, { extraCollections: [otherCollection] });
  send({ type: "playlists", playlists: [{ ...warmup, filter_model: {} }] });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
  await filterAndSwitchCollection(page);
  await expectDefaultView(page);
});

test("switching collections keeps manual filters and sorting", async ({
  page,
}) => {
  await openApp(page, { extraCollections: [otherCollection] });
  await titleColumn(page).getByText("Title", { exact: true }).click();
  await filterAndSwitchCollection(page);
  await expectFilteredView(page);
});

test("opening another collection's playlist applies its view", async ({
  page,
}) => {
  const { send, collection, messages } = await openApp(page, {
    extraCollections: [otherCollection],
    holdCollection: otherCollection,
  });
  const other = {
    ...warmup,
    id: "p2",
    name: "Evening",
    collection: otherCollection,
  };
  send({
    type: "playlists",
    playlists: [{ ...warmup, filter_model: {}, sort_model: [] }, other],
  });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
  await page.getByRole("button", { name: "Warmup", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Evening/ }).click();
  const selections = () => messages.filter((m) => m.type === "set-collection");
  await expect.poll(() => selections().at(-1)?.path).toBe(otherCollection);
  const id = selections().at(-1)!.id;
  // A track edit refreshes the old collection before the selection reply.
  send([
    { type: "collection-info", collection },
    { type: "notification", kind: "info", message: "Track updated" },
  ]);
  await expect(toastText(page, "Track updated")).toBeVisible();
  await expect(collectionMenu(page)).toHaveText("Other");
  send([
    {
      type: "collection-info",
      id,
      collection: { ...collection, path: otherCollection },
    },
    { type: "notification", kind: "info", message: "Other opened" },
  ]);
  await expect(toastText(page, "Other opened")).toBeVisible();
  expect(selections().map((m) => m.path)).toEqual([
    collection.path,
    otherCollection,
  ]);
  await expect(collectionMenu(page)).toHaveText("Other");
  await expect(
    page.getByRole("button", { name: "Evening", exact: true }),
  ).toBeVisible();
  await expectFilteredView(page);
});

for (const change of ["collections", "collection-info"] as const) {
  test(`a backend collection switch via ${change} clears the playlist view`, async ({
    page,
  }) => {
    const { send, collection } = await openWarmup(page);
    const other = { ...collection, path: otherCollection };
    send(
      change === "collections"
        ? { type: change, collections: [other] }
        : { type: change, collection: other },
    );
    await expect(collectionMenu(page)).toHaveText("Other");
    await expectDefaultView(page);
  });
}

for (const batched of [false, true]) {
  test(`renaming the open collection keeps its playlist${batched ? " in a batch" : ""}`, async ({
    page,
  }) => {
    const { send, collection } = await openWarmup(page);
    const renamed = { ...collection, path: "/audit/Renamed.db" };
    const info = { type: "collection-info", collection: renamed };
    const updates = [
      {
        type: "collections",
        collections: [{ ...collection, path: otherCollection }, renamed],
      },
      {
        type: "playlists",
        playlists: [{ ...warmup, collection: renamed.path }],
      },
    ];
    if (batched) send([info, ...updates]);
    else {
      send(info);
      await expect(collectionMenu(page)).toHaveText("Select collection");
      send(updates);
    }
    await expect(collectionMenu(page)).toHaveText("Renamed");
    await expect(
      page.getByRole("button", { name: "Warmup", exact: true }),
    ).toBeVisible();
    await expectFilteredView(page);
  });
}

test("switching after a playlist disappears keeps manual filters and sorting", async ({
  page,
}) => {
  const { send } = await openApp(page, { extraCollections: [otherCollection] });
  send({
    type: "playlists",
    playlists: [{ ...warmup, filter_model: {}, sort_model: [] }],
  });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
  await expect(
    page.getByRole("button", { name: "Warmup", exact: true }),
  ).toBeVisible();
  send({ type: "playlists", playlists: [] });
  await expect(
    page.getByRole("button", { name: "Playlists", exact: true }),
  ).toBeVisible();
  await titleColumn(page).getByText("Title", { exact: true }).click();
  await filterAndSwitchCollection(page);
  await expectFilteredView(page);
});

async function createCollection(page: Page, name: string) {
  const app = await openWarmup(page);
  await collectionMenu(page).click();
  await page.getByRole("menuitem", { name: /New collection/ }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox").fill(name);
  await dialog.getByRole("button", { name: "Create", exact: true }).click();
  await expect
    .poll(() =>
      app.messages.some(
        (m) => m.type === "create-collection" && m.name === name,
      ),
    )
    .toBe(true);
  return app;
}

test("a failed create keeps the active playlist and its view", async ({
  page,
}) => {
  const { send } = await createCollection(page, "Other");
  const message = "Cannot create collection — file already exists";
  send({ type: "notification", kind: "error", message });
  await expect(toastText(page, message)).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Warmup", exact: true }),
  ).toBeVisible();
  await expectFilteredView(page);
});

test("opening a newly created collection resets the playlist view", async ({
  page,
}) => {
  const { send, collection, tracks } = await createCollection(page, "Fresh");
  const fresh = { path: "/audit/Fresh.db", size: 0 };
  send({ type: "collections", collections: [collection, fresh] });
  await collectionMenu(page).click();
  await expect(
    page.getByRole("menuitemradio", { name: "Fresh" }),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  // The mock uses collection.size to answer set-collection.
  collection.size = 0;
  send({ type: "collection-info", collection: fresh });
  await expect(collectionMenu(page)).toHaveText("Fresh");
  await expect(
    page.getByRole("heading", { name: "Your collection is empty" }),
  ).toBeVisible();
  // The first tracks arrive and mount the grid.
  collection.size = tracks.length;
  send({
    type: "collection-info",
    collection: { ...fresh, size: tracks.length },
  });
  await expectDefaultView(page);
});

test("importing a collection leaves the open playlist", async ({ page }) => {
  const { messages, send } = await openWarmup(page);
  const dialog = await pickCollectionFile(page);
  await dialog.getByRole("button", { name: "Import" }).click();
  const imports = () => messages.filter((m) => m.type === "import-collection");
  await expect.poll(() => imports().length).toBe(1);
  const { id } = imports()[0] as { id: number };
  send({ type: "collection-imported", id, path: "/audit/Warm-up sets.db" });
  await expect(dialog).toHaveCount(0);
  await expectDefaultView(page);
});

test("a playlist can be left for no playlist", async ({ page }) => {
  const { send } = await openApp(page);
  send({
    type: "playlists",
    playlists: [
      {
        id: "p1",
        name: "Warmup",
        collection: "/audit/collection.db",
        filter_model: {},
        sort_model: [{ colId: "title", sort: "asc" }],
        limit: null,
        spotify: null,
        youtube: null,
        updated_at: 1,
        spotify_status: null,
        youtube_status: null,
      },
    ],
  });
  const titleHeader = page.locator('.ag-header-cell[col-id="title"]');
  const openWarmup = async () => {
    await page.getByRole("button", { name: "Playlists", exact: true }).click();
    await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
    await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
    await expect(page.locator(".view-summary-trigger")).toHaveText(
      "by Title, A to Z",
    );
  };

  await openWarmup();
  await page.getByRole("button", { name: "Warmup", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /No playlist/ }).click();
  await expect(
    page.getByRole("button", { name: "Playlists", exact: true }),
  ).toBeVisible();
  await expect(titleHeader).toHaveAttribute("aria-sort", "none");
  await expect(page.locator(".view-summary-trigger")).toHaveCount(0);

  // Resetting the view leaves the playlist rather than modifying it.
  await openWarmup();
  await page
    .getByRole("button", { name: "Reset filters and sorting", exact: true })
    .click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "none");
  await expect(page.locator(".view-summary-trigger")).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: "Playlists", exact: true }),
  ).toBeVisible();
});

test("leaving a playlist on an empty collection resets its view", async ({
  page,
}) => {
  const { send, tracks, collection } = await openApp(page, { empty: true });
  send({ type: "playlists", playlists: [warmup] });
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /Warmup/ }).click();
  await page.getByRole("button", { name: "Warmup", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /No playlist/ }).click();
  await expect(
    page.getByRole("button", { name: "Playlists", exact: true }),
  ).toBeVisible();

  // Tracks arrive: the grid mounts with the collection's default view.
  tracks.push(...structuredClone(exampleTracks));
  collection.size = tracks.length;
  send({ type: "collection-info", collection });
  await expect(
    page
      .locator('.ag-row[row-index="0"]')
      .getByText("Example track 1", { exact: true }),
  ).toBeVisible();
  await expect(page.locator('.ag-header-cell[col-id="title"]')).toHaveAttribute(
    "aria-sort",
    "none",
  );
  await expect(
    page.getByRole("button", { name: "Reset filters and sorting" }),
  ).toHaveCount(0);
});

test("no playlist resets a filtered view", async ({ page }) => {
  const { send } = await openApp(page);
  send({
    type: "playlists",
    playlists: [
      {
        id: "p1",
        name: "Warmup",
        collection: "/audit/collection.db",
        filter_model: {},
        sort_model: [],
        limit: null,
        spotify: null,
        youtube: null,
        updated_at: 1,
        spotify_status: null,
        youtube_status: null,
      },
    ],
  });
  const titleHeader = page.locator('.ag-header-cell[col-id="title"]');
  await titleHeader.getByText("Title", { exact: true }).click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "ascending");
  await page.getByRole("button", { name: "Playlists", exact: true }).click();
  await page.getByRole("menuitemradio", { name: /No playlist/ }).click();
  await expect(titleHeader).toHaveAttribute("aria-sort", "none");
});

test("cancelling while the file is read doesn't import it @webkit", async ({
  page,
}) => {
  // Holds every file read until released.
  await page.addInitScript(() => {
    const read = FileReader.prototype.readAsDataURL;
    const w = window as { releaseRead?: () => void };
    FileReader.prototype.readAsDataURL = function (blob) {
      w.releaseRead = () => read.call(this, blob);
    };
  });
  const { messages } = await openApp(page);
  const dialog = await pickCollectionFile(page);
  await dialog.getByRole("button", { name: "Import" }).click();
  await expect
    .poll(() => page.evaluate(() => "releaseRead" in window))
    .toBe(true);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toHaveCount(0);
  await page.evaluate(() =>
    (window as { releaseRead?: () => void }).releaseRead?.(),
  );
  await page.waitForTimeout(200);
  expect(messages.filter((m) => m.type === "import-collection")).toEqual([]);
});

test("the collection widget opens the open collection's stats", async ({
  page,
}) => {
  const { send } = await openApp(page);
  // The collection is open: opening it clears any stats sent before.
  await expect(page.locator('.ag-row[row-index="0"]')).toBeVisible();
  const stats = page.locator(".collection-group .collection-stats");
  await expect(stats).toBeDisabled();
  send({
    type: "collection-stats",
    top_artists_five_star: [
      { name: "Example artist", count: 3, weighted_avg_days_since_release: 10 },
    ],
    top_artists_four_plus: [],
    top_labels_five_star: [],
    top_labels_four_plus: [],
  });
  await stats.click();
  await expect(
    page.getByRole("dialog").getByText("Collection stats", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("dialog").getByText("Example artist", { exact: true }),
  ).toBeVisible();
  await page.keyboard.press("Escape");

  // Another collection opens: its stats come after, and until then (or if they never
  // do) there are none to show, not the previous collection's.
  send({
    type: "collection-info",
    collection: { path: "/tmp/other.db", size: 42 },
  });
  await expect(stats).toBeDisabled();
  send({
    type: "collection-stats",
    top_artists_five_star: [
      { name: "Other artist", count: 2, weighted_avg_days_since_release: 5 },
    ],
    top_artists_four_plus: [],
    top_labels_five_star: [],
    top_labels_four_plus: [],
  });
  await stats.click();
  await expect(
    page.getByRole("dialog").getByText("Other artist", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("dialog").getByText("Example artist", { exact: true }),
  ).toHaveCount(0);
});

test("the current view exports to a JSON file, optionally with user data", async ({
  page,
}) => {
  await page.addInitScript(() => {
    (window as { __STEREO_DESKTOP__?: boolean }).__STEREO_DESKTOP__ = true;
  });
  const { messages, send } = await openApp(page);
  const exports = () =>
    messages.filter((m) => m.type === "prepare-tracks-download");

  await page.getByRole("button", { name: "Export tracks" }).click();
  await page.getByRole("menuitem", { name: "JSON file" }).last().click();
  const dialog = page.getByRole("dialog", { name: "Export to JSON" });
  await expect(dialog.getByText(/Saves \d+ tracks? as/)).toBeVisible();
  const name = dialog.getByRole("textbox", { name: "File name" });
  await expect(name).toHaveValue("collection");
  await name.fill("for a friend");
  await dialog
    .getByRole("checkbox", { name: "Include ratings and play history" })
    .check();
  await dialog.getByRole("button", { name: "Export" }).click();
  await expect(dialog).toHaveCount(0);

  await expect.poll(() => exports().length).toBe(1);
  const request = exports()[0] as {
    id: number;
    name: string;
    tracks: { yt_id: string }[];
    include_user_data: boolean;
  };
  expect(request.name).toBe("for a friend");
  expect(request.include_user_data).toBe(true);
  expect(request.tracks.length).toBeGreaterThan(0);

  send({ type: "collection-download", id: request.id, token: "fixture" });
  const download = page.getByRole("dialog", { name: "Download Tracks" });
  await expect(download.getByText("for a friend.json")).toBeVisible();
  await expect(
    download.getByRole("link", { name: "Download" }),
  ).toHaveAttribute("href", "/collection-download/fixture");
});

test.describe("YouTube video import", () => {
  const video = {
    type: "youtube-video-info",
    title: "K-Lone - Yelli (Luna Remix) [Official Video]",
    channel: "Club Records",
    track: {
      yt_id: "a1B-cD_eFgh",
      title: "Yelli",
      artists: ["K-Lone"],
      mix_name: "Luna Remix",
    },
  };

  async function openImport(page: Page) {
    const { messages, send, collection } = await openApp(page);
    const dialog = page.getByRole("dialog", { name: "Import YouTube video" });
    const review = page.getByRole("dialog", { name: "Review track" });
    const input = dialog.getByRole("textbox", { name: "Video URL or ID" });
    const lookups = () =>
      messages.filter((m) => m.type === "lookup-youtube-video");
    const adds = () => messages.filter((m) => m.type === "add-tracks");
    const open = async () => {
      await page.getByRole("button", { name: "Import tracks" }).click();
      await page.getByRole("menuitem", { name: "YouTube video" }).click();
      await expect(input).toHaveValue("");
    };
    const lookup = async (value: string) => {
      const index = lookups().length;
      await input.fill(value);
      await dialog.getByRole("button", { name: "Look up video" }).click();
      await expect
        .poll(() => lookups()[index])
        .toEqual({
          type: "lookup-youtube-video",
          id: expect.any(Number),
          input: value.trim(),
          collection: collection.path,
        });
      return lookups()[index].id;
    };
    await open();
    return {
      dialog,
      review,
      input,
      lookup,
      open,
      send,
      adds,
      collection,
      messages,
    };
  }

  test("reviews enriched metadata and adds only the confirmed edits", async ({
    page,
  }) => {
    const { review, lookup, send, adds, collection } = await openImport(page);
    const id = await lookup(
      "https://music.youtube.com/watch?list=PL123&v=a1B-cD_eFgh",
    );
    const track = {
      ...video.track,
      bpm: 128,
      label: "Example Label",
      bp_id: 123,
    };
    send({ ...video, id, track });
    await expect(review.getByText(video.title)).toBeVisible();
    await expect(review.getByText(/Club Records/)).toBeVisible();
    await expect(review.getByLabel("YouTube video ID")).not.toBeEditable();
    await expect(review.getByLabel("Artists")).toHaveValue("K-Lone");
    await expect(review.getByLabel("Label", { exact: true })).toHaveValue(
      track.label,
    );
    await review.getByLabel("Title").fill("Corrected title");
    await review.getByLabel("Mix name").fill("Luna Bootleg");
    expect(adds()).toEqual([]);
    await review.getByRole("button", { name: "Add track" }).click();
    await expect(review).toHaveCount(0);
    await expect.poll(adds).toEqual([
      {
        type: "add-tracks",
        collection: collection.path,
        overwrite_existing: false,
        tracks: [
          { ...track, title: "Corrected title", mix_name: "Luna Bootleg" },
        ],
      },
    ]);
  });

  for (const [reason, value, message] of [
    [
      "invalid input",
      "not a video",
      "Enter a YouTube or YouTube Music video URL or an 11-character video ID.",
    ],
    [
      "playlist link",
      "https://youtube.com/playlist?list=PL123",
      "For a playlist, choose YouTube playlist in the Import menu.",
    ],
    [
      "duplicate video",
      video.track.yt_id,
      "This video is already in the collection.",
    ],
    [
      "unavailable video",
      "https://youtu.be/a1B-cD_eFgh",
      "Could not load this YouTube video.",
    ],
  ]) {
    test(`shows an inline error for ${reason}`, async ({ page }) => {
      const { dialog, input, lookup, send, adds } = await openImport(page);
      send({ type: "error-reply", id: await lookup(value), message });
      await expect(dialog.getByText(message).first()).toBeVisible();
      await input.fill("new input");
      await expect(dialog.getByText(message)).toHaveCount(0);
      expect(adds()).toEqual([]);
    });
  }

  test("reviews a bare ID without a catalog match and cancels without adding", async ({
    page,
  }) => {
    const { review, lookup, send, adds } = await openImport(page);
    send({
      ...video,
      id: await lookup(video.track.yt_id),
      track: { ...video.track, bp_id: null, bpm: null, label: null },
    });
    await expect(review.getByLabel("Title")).toHaveValue("Yelli");
    await expect(review.getByLabel("Mix name")).toHaveValue("Luna Remix");
    await expect(review.getByLabel("Label", { exact: true })).toHaveValue("");
    await review.getByText("Advanced identifiers").click();
    await expect(review.getByLabel("Beatport ID")).toHaveValue("");
    await review.getByRole("button", { name: "Cancel" }).click();
    await expect(review).toHaveCount(0);
    expect(adds()).toEqual([]);
  });

  test("a manual metadata retry uses the edits and only updates the same unchanged draft", async ({
    page,
  }) => {
    const { review, lookup, send, open, messages, adds } =
      await openImport(page);
    const fixups = () => messages.filter((m) => m.type === "fixup-track");
    const fill = review.getByRole("button", { name: "Fill missing metadata" });
    const title = review.getByLabel("Title");
    const label = review.getByLabel("Label", { exact: true });
    const reply = (index: number, result: string) => ({
      type: "fixup-track-reply",
      id: fixups()[index].id,
      track: { ...video.track, label: result },
    });
    send({ ...video, id: await lookup(video.track.yt_id) });
    await title.fill("Corrected title");
    await fill.click();
    await expect
      .poll(() => fixups()[0]?.track)
      .toEqual({
        ...video.track,
        title: "Corrected title",
      });
    await title.fill("Another edit");
    send(reply(0, "Stale"));
    await expect(fill).toBeEnabled();
    await expect(title).toHaveValue("Another edit");
    await expect(label).toHaveValue("");

    await fill.click();
    await expect.poll(fixups).toHaveLength(2);
    await review.getByRole("button", { name: "Cancel" }).click();
    await open();
    send({ ...video, id: await lookup(video.track.yt_id) });
    await fill.click();
    await expect.poll(fixups).toHaveLength(3);
    send([reply(2, "Correct label"), reply(1, "Old draft")]);
    await expect(label).toHaveValue("Correct label");
    await expect(review.getByText(video.title)).toBeVisible();
    expect(adds()).toEqual([]);
  });

  test("ignores closed and superseded lookups and drops review on a collection change", async ({
    page,
  }) => {
    const { dialog, review, lookup, send, open, adds } = await openImport(page);
    const closed = await lookup("oldVideo001");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await open();
    const stale = await lookup("oldVideo002");
    const id = await lookup(video.track.yt_id);
    send([
      { ...video, id: closed },
      { ...video, id: stale },
      { type: "error-reply", id, message: "Try again" },
    ]);
    await expect(dialog.getByText("Try again").first()).toBeVisible();
    send({ ...video, id: await lookup(video.track.yt_id) });
    await expect(review).toBeVisible();
    send({
      type: "collection-info",
      collection: { path: "/audit/renamed.db", size: 12 },
    });
    await expect(review).toHaveCount(0);
    expect(adds()).toEqual([]);
  });
});

test("a JSON file of tracks imports into the open collection", async ({
  page,
}) => {
  const { messages, send } = await openApp(page);
  const imports = () => messages.filter((m) => m.type === "import-tracks");
  const file = JSON.stringify({
    format: "stereo-tracks",
    version: 1,
    tracks: [],
  });

  await page.getByRole("button", { name: "Import tracks" }).click();
  await page.getByRole("menuitem", { name: "JSON file" }).click();
  const dialog = page.getByRole("dialog", { name: "Import from JSON" });
  const importButton = dialog.getByRole("button", { name: "Import" });
  await expect(importButton).toBeDisabled();
  await dialog.locator('input[type="file"]').setInputFiles({
    name: "tracks.json",
    mimeType: "application/json",
    buffer: Buffer.from(file),
  });
  await importButton.click();
  await expect.poll(imports).toEqual([
    {
      type: "import-tracks",
      id: expect.any(Number),
      collection: "/audit/collection.db",
      // Parsed, so that it isn't escaped into a string.
      data: JSON.parse(file),
      keep_user_data: false,
    },
  ]);

  // A refusal keeps the file and choices, saying why.
  const first = imports()[0] as { id: number };
  const keep = dialog.getByRole("checkbox", {
    name: "Keep ratings and play history",
  });
  send({ type: "error-reply", id: first.id, message: "Not a tracks file" });
  await expect(dialog.getByText("Not a tracks file").first()).toBeVisible();
  await keep.check();
  await importButton.click();
  await expect.poll(() => imports().length).toBe(2);
  const second = imports()[1] as { id: number; keep_user_data: boolean };
  expect(second.keep_user_data).toBe(true);
  send({ type: "tracks-imported", id: second.id, imported: 3, skipped: 1 });
  await expect(dialog).toHaveCount(0);
  await expect(
    page
      .getByRole("region", { name: "Notifications" })
      .getByText("Imported 3 tracks, skipped 1 track already in collection"),
  ).toBeVisible();

  // Each import opts into someone else's ratings afresh.
  await page.getByRole("button", { name: "Import tracks" }).click();
  await page.getByRole("menuitem", { name: "JSON file" }).click();
  await expect(keep).not.toBeChecked();
  await keep.check();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await page.getByRole("button", { name: "Import tracks" }).click();
  await page.getByRole("menuitem", { name: "JSON file" }).click();
  await expect(keep).not.toBeChecked();

  // A file that isn't JSON is refused before it is sent.
  await dialog.locator('input[type="file"]').setInputFiles({
    name: "tracks.json",
    mimeType: "application/json",
    buffer: Buffer.from("not json"),
  });
  await importButton.click();
  await expect(dialog.getByText(/isn't a JSON file/).first()).toBeVisible();
  expect(imports().length).toBe(2);
});

test("exporting an empty view to JSON says there's nothing to export", async ({
  page,
}) => {
  // A view filtered down to nothing.
  await page.addInitScript(() =>
    localStorage.setItem(
      "stereo_app_grid_state_v2",
      JSON.stringify({
        filter: {
          filterModel: {
            title: { filterType: "text", type: "contains", filter: "none" },
          },
        },
      }),
    ),
  );
  const { messages } = await openApp(page);
  await expect(
    page.getByRole("heading", { name: "No tracks match these filters" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Export tracks" }).click();
  await page.getByRole("menuitem", { name: "JSON file" }).last().click();
  await expect(
    page
      .getByRole("region", { name: "Notifications" })
      .getByText("No tracks in this view to export"),
  ).toBeVisible();
  await expect(
    page.getByRole("dialog", { name: "Export to JSON" }),
  ).toHaveCount(0);
  expect(messages.filter((m) => m.type === "prepare-tracks-download")).toEqual(
    [],
  );
});

const updateRelease = {
  version: "0.2.0",
  url: "https://github.com/buntec/stereo/releases/tag/v0.2.0",
  published_at: "2026-11-22T16:18:52Z",
};

test("the version shows whether a newer release is out", async ({ page }) => {
  const { send } = await openApp(page);
  await expect(page.getByText("vtest", { exact: true })).toBeVisible();
  // Nothing until the backend has checked.
  await expect(page.getByRole("button", { name: /^Stereo / })).toHaveCount(0);

  send({
    type: "update-check",
    status: {
      state: "available",
      latest: updateRelease,
      checked_at: new Date(Date.now() - 3 * 3600_000).toISOString(),
    },
  });
  const available = page.getByRole("button", {
    name: "Stereo v0.2.0 is available",
  });
  await available.hover();
  const card = page.getByRole("dialog", { name: "Stereo v0.2.0 is available" });
  await expect(card).toContainText("You're running vtest.");
  await expect(card).toContainText("Checked 3 h ago");
  await expect(
    card.getByRole("link", { name: /What's new in v0\.2\.0/ }),
  ).toHaveAttribute("href", updateRelease.url);

  await page.mouse.move(0, 400);
  await expect(card).toBeHidden();
  send({
    type: "update-check",
    status: {
      state: "up-to-date",
      latest: { ...updateRelease, url: "javascript:alert(1)" },
      checked_at: new Date(Date.now() - 2 * 86400_000).toISOString(),
    },
  });
  await page.getByRole("button", { name: "Stereo is up to date" }).hover();
  const upToDate = page.getByRole("dialog", { name: "Stereo is up to date" });
  await expect(upToDate).toContainText("Checked on ");
  // The backend decides whether versions are equal; the card just names them.
  await expect(upToDate).toContainText(
    "You're running vtest.The latest release is v0.2.0.",
  );
  // Only release pages are linked.
  await expect(
    upToDate.getByRole("link", { name: /Release notes for v0\.2\.0/ }),
  ).toHaveAttribute("href", "https://github.com/buntec/stereo/releases");

  // A failed refresh leaves a recent result standing, but mentions it.
  await page.mouse.move(0, 400);
  await expect(upToDate).toBeHidden();
  send({
    type: "update-check",
    status: {
      state: "up-to-date",
      latest: updateRelease,
      checked_at: new Date(Date.now() - 86400_000).toISOString(),
      refresh_error: {
        message: "network is unreachable",
        failed_at: new Date().toISOString(),
        is_stale: false,
      },
    },
  });
  await page.getByRole("button", { name: "Stereo is up to date" }).hover();
  await expect(upToDate).toContainText(
    "Checking again failed just now: network is unreachable",
  );

  // Once the result is old, the failure turns the icon into a warning.
  await page.mouse.move(0, 400);
  await expect(upToDate).toBeHidden();
  send({
    type: "update-check",
    status: {
      state: "up-to-date",
      latest: updateRelease,
      checked_at: new Date(Date.now() - 5 * 86400_000).toISOString(),
      refresh_error: {
        message: "connection refused",
        failed_at: new Date(Date.now() - 20 * 60_000).toISOString(),
        is_stale: true,
      },
    },
  });
  await page
    .getByRole("button", { name: "Couldn't check for updates" })
    .hover();
  const stale = page.getByRole("dialog", {
    name: "Couldn't check for updates",
  });
  await expect(stale).toContainText(
    "The latest release was v0.2.0 when checked.",
  );
  await expect(stale).toContainText("Checked on ");
  await expect(stale).toContainText(
    "Checking again failed 20 min ago: connection refused",
  );
  await expect(
    stale.getByRole("link", { name: /Release notes for v0\.2\.0/ }),
  ).toHaveAttribute("href", updateRelease.url);

  await page.mouse.move(0, 400);
  await expect(stale).toBeHidden();
  send({
    type: "update-check",
    status: {
      state: "error",
      message: "GitHub replied 403 Forbidden",
      checked_at: new Date().toISOString(),
    },
  });
  await page
    .getByRole("button", { name: "Couldn't check for updates" })
    .hover();
  await expect(
    page.getByRole("dialog", { name: "Couldn't check for updates" }),
  ).toContainText("GitHub replied 403 Forbidden");
});

test("the version card checks for updates on request", async ({ page }) => {
  const { messages, send } = await openApp(page);
  send({
    type: "update-check",
    status: {
      state: "up-to-date",
      latest: { ...updateRelease, version: "0.1.0" },
      checked_at: new Date(Date.now() - 3 * 3600_000).toISOString(),
    },
  });
  await page.getByRole("button", { name: "Stereo is up to date" }).click();
  const card = page.getByRole("dialog", { name: "Stereo is up to date" });
  const checkNow = card.getByRole("button", { name: "Check now" });
  await checkNow.click();
  const requests = () =>
    messages.filter((message) => message.type === "check-for-updates");
  await expect.poll(() => requests().length).toBe(1);
  await expect(checkNow).toHaveAttribute("aria-busy", "true");

  send({
    type: "error-reply",
    id: requests()[0].id,
    message: "update checks are off",
  });
  await expect(card).toContainText("Couldn't check: update checks are off");
  await expect(checkNow).not.toHaveAttribute("aria-busy", "true");
  // Focus stays on the button, so the outcome is announced.
  await expect(card.locator("div[role=status]")).toHaveText(
    "Couldn't check: update checks are off",
  );

  await checkNow.click();
  await expect.poll(() => requests().length).toBe(2);
  send({
    type: "update-check-reply",
    id: requests()[1].id,
    status: {
      state: "available",
      latest: updateRelease,
      checked_at: new Date().toISOString(),
    },
  });
  await expect(
    page.getByRole("button", { name: "vtest, Stereo v0.2.0 is available" }),
  ).toBeVisible();
  const updated = page.getByRole("dialog", {
    name: "Stereo v0.2.0 is available",
  });
  await expect(updated.locator("div[role=status]")).toHaveText(
    "Stereo v0.2.0 is available",
  );
  await expect(updated).not.toContainText("Couldn't check");
});

test("a manual update check outlasts a stalled GitHub request", async ({
  page,
}) => {
  await page.clock.install();
  const { messages, send } = await openApp(page);
  const status = (checked_at: string) => ({
    state: "up-to-date" as const,
    latest: { ...updateRelease, version: "0.1.0" },
    checked_at,
  });
  send({ type: "update-check", status: status(new Date().toISOString()) });
  await page.getByRole("button", { name: "Stereo is up to date" }).click();
  const card = page.getByRole("dialog", { name: "Stereo is up to date" });
  const checkNow = card.getByRole("button", { name: "Check now" });
  const requests = () =>
    messages.filter((message) => message.type === "check-for-updates");

  // The backend gives up on GitHub after 30 s; its reply still lands.
  await checkNow.click();
  await expect.poll(() => requests().length).toBe(1);
  await page.clock.runFor(31_000);
  await expect(checkNow).toHaveAttribute("aria-busy", "true");
  // The page's clock has run ahead of the test's.
  const failedAt = await page.evaluate(() => new Date().toISOString());
  send({
    type: "update-check-reply",
    id: requests()[0].id,
    status: {
      ...status(failedAt),
      refresh_error: {
        message: "operation timed out",
        failed_at: failedAt,
        is_stale: false,
      },
    },
  });
  await expect(card.locator("div[role=status]")).toContainText(
    "Checking again failed just now: operation timed out",
  );
  await expect(card).not.toContainText("didn't answer");

  // A backend that doesn't answer at all is reported, until a status arrives.
  await checkNow.click();
  await expect.poll(() => requests().length).toBe(2);
  await page.clock.runFor(46_000);
  await expect(card).toContainText(
    "Couldn't check: The backend didn't answer.",
  );
  send({ type: "update-check", status: status(failedAt) });
  await expect(card).not.toContainText("Couldn't check");
});

test(
  "the update details open from the keyboard",
  { tag: "@webkit" },
  async ({ page }) => {
    const { send } = await openApp(page);
    send({
      type: "update-check",
      status: {
        state: "available",
        latest: updateRelease,
        checked_at: new Date().toISOString(),
      },
    });
    const button = page.getByRole("button", {
      name: "Stereo v0.2.0 is available",
    });
    const card = page.getByRole("dialog", {
      name: "Stereo v0.2.0 is available",
    });
    await button.focus();
    await expect(card).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(card).toBeHidden();
    await expect(button).toBeFocused();
    // Pressing the focused button opens it again.
    await page.keyboard.press("Enter");
    await expect(card).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(card).toBeHidden();
    await page.keyboard.press("Space");
    await expect(card).toBeVisible();
  },
);

test.describe("on a touch screen", () => {
  test.use({ hasTouch: true });

  test(
    "a tap on the update icon shows the details",
    {
      tag: "@webkit",
    },
    async ({ page }) => {
      const { send } = await openApp(page);
      send({
        type: "update-check",
        status: {
          state: "error",
          message: "GitHub replied 403 Forbidden",
          checked_at: new Date().toISOString(),
        },
      });
      await page
        .getByRole("button", { name: "Couldn't check for updates" })
        .tap();
      await expect(
        page.getByRole("dialog", { name: "Couldn't check for updates" }),
      ).toContainText("GitHub replied 403 Forbidden");
    },
  );
});
