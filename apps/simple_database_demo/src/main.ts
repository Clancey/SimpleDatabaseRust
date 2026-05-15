import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./styles.css";

type DatasetInfo = {
  id: string;
  label: string;
  detail: string;
};

type Group = {
  group_string: string;
  row_count: number;
  order: number;
};

type RowObject = Record<string, unknown>;

type CacheStats = {
  row_limit: number;
  object_limit: number;
  group_limit: number;
  rows_cached: number;
  objects_cached: number;
  groups_cached: number;
};

type BindValue = {
  type: string;
  value?: unknown;
};

type RowChange = {
  table: string;
  primary_key?: BindValue | null;
  before?: RowObject | null;
  after?: RowObject | null;
};

type ChangeSet = {
  id: number;
  table: string;
  kind: string;
  rows: RowChange[];
  affected: number;
  requires_refresh: boolean;
};

type GithubSyncSummary = {
  full_name: string;
  database_path: string;
  issues: number;
  pull_requests: number;
  discussions: number;
  discussions_skipped: boolean;
  total_items: number;
};

type DebugMetrics = {
  process_cpu_percent: number;
  process_memory_bytes: number;
  process_virtual_memory_bytes: number;
  total_memory_bytes: number;
  used_memory_bytes: number;
  cpu_count: number;
};

type PerformanceWithMemory = Performance & {
  memory?: {
    usedJSHeapSize: number;
    totalJSHeapSize: number;
    jsHeapSizeLimit: number;
  };
};

type VirtualItem =
  | {
      kind: "header";
      key: string;
      groupIndex: number;
      top: number;
      height: number;
    }
  | {
      kind: "row";
      key: string;
      groupIndex: number;
      rowIndex: number;
      top: number;
      height: number;
    };

type GroupLayout = {
  group: Group;
  groupIndex: number;
  headerTop: number;
  rowsTop: number;
  end: number;
};

const HEADER_HEIGHT = 34;
const ROW_HEIGHT = 58;
const OVERSCAN_ROWS = 24;
const PRELOAD_ROWS = 120;
const WINDOW_SIZE = 192;
const MAX_CLIENT_ROW_CACHE = 8_000;
const MAX_SCROLL_VELOCITY = 5_800;
const MOMENTUM_FRICTION = 0.92;
const MAX_SCROLL_SPACER_HEIGHT = 24_000_000;

const tabs = document.querySelector<HTMLDivElement>("#dataset-tabs")!;
const detail = document.querySelector<HTMLParagraphElement>("#dataset-detail")!;
const quickJump = document.querySelector<HTMLDivElement>("#quick-jump")!;
const scroller = document.querySelector<HTMLDivElement>("#scroller")!;
const spacer = document.querySelector<HTMLDivElement>("#spacer")!;
const items = document.querySelector<HTMLDivElement>("#items")!;
const addRow = document.querySelector<HTMLButtonElement>("#add-row")!;
const reseed = document.querySelector<HTMLButtonElement>("#reseed")!;
const searchBox = document.querySelector<HTMLInputElement>("#search-box")!;
const rowLimit = document.querySelector<HTMLInputElement>("#row-limit")!;
const objectLimit = document.querySelector<HTMLInputElement>("#object-limit")!;
const groupLimit = document.querySelector<HTMLInputElement>("#group-limit")!;
const applyCache = document.querySelector<HTMLButtonElement>("#apply-cache")!;
const cacheStats = document.querySelector<HTMLSpanElement>("#cache-stats")!;
const githubRepo = document.querySelector<HTMLInputElement>("#github-repo")!;
const githubToken = document.querySelector<HTMLInputElement>("#github-token")!;
const syncGithub = document.querySelector<HTMLButtonElement>("#sync-github")!;
const githubStatus = document.querySelector<HTMLSpanElement>("#github-status")!;
const githubScreens = document.querySelector<HTMLDivElement>("#github-screens")!;
const debugStatus = document.querySelector<HTMLSpanElement>("#debug-status")!;
const debugFps = document.querySelector<HTMLElement>("#debug-fps")!;
const debugCpu = document.querySelector<HTMLElement>("#debug-cpu")!;
const debugMemory = document.querySelector<HTMLElement>("#debug-memory")!;
const debugJsHeap = document.querySelector<HTMLElement>("#debug-js-heap")!;
const debugDomRows = document.querySelector<HTMLElement>("#debug-dom-rows")!;
const debugRowCache = document.querySelector<HTMLElement>("#debug-row-cache")!;

const GITHUB_SCREENS = [
  { id: "github:issues", label: "Issues", placeholder: "Search issues in local SQLite..." },
  { id: "github:pull_requests", label: "Pull requests", placeholder: "Search pull requests in local SQLite..." },
  { id: "github:discussions", label: "Discussions", placeholder: "Search discussions in local SQLite..." },
];

let datasets: DatasetInfo[] = [];
let selectedDataset = "contacts";
let selectedSearch = "";
let currentGithubRepo: GithubSyncSummary | null = null;
let groups: Group[] = [];
let groupLayouts: GroupLayout[] = [];
let totalHeight = 0;
let physicalTotalHeight = 0;
let rowCache = new Map<string, RowObject>();
let rowCacheOrder: string[] = [];
let loadingWindows = new Set<string>();
let animationByPrimaryKey = new Map<string, string>();
let renderQueued = false;
let scrollVelocity = 0;
let momentumFrame = 0;
let lastMomentumTime = 0;
let searchTimer = 0;
let latestDebugMetrics: DebugMetrics | null = null;
let latestFps = 0;
let fpsFrameCount = 0;
let fpsSampleStart = performance.now();

async function boot() {
  startDebugHud();
  datasets = await invoke<DatasetInfo[]>("datasets");
  selectedDataset = datasets[0]?.id ?? "contacts";
  renderTabs();
  await ensureSelectedDataset();
  await Promise.all([refreshGroups(), refreshCacheStats()]);
  await listen<ChangeSet>("database-change", async (event) => {
    await applyChange(event.payload);
  });
  renderGithubScreens();
}

function renderTabs() {
  tabs.innerHTML = "";
  for (const dataset of datasets) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = dataset.label;
    button.className = dataset.id === selectedDataset ? "selected" : "";
    button.addEventListener("click", async () => {
      if (selectedDataset === dataset.id) {
        return;
      }
      selectedDataset = dataset.id;
      selectedSearch = "";
      searchBox.value = "";
      resetClientRows();
      scroller.scrollTop = 0;
      renderTabs();
      renderGithubScreens();
      setBusyDetail("Preparing SQLite dataset...");
      await ensureSelectedDataset();
      await refreshGroups();
    });
    tabs.append(button);
  }
  detail.textContent =
    datasets.find((dataset) => dataset.id === selectedDataset)?.detail ??
    githubDetail() ??
    "Grouped and sorted data streamed from SQLite.";
  searchBox.placeholder = searchPlaceholder();
}

function setBusyDetail(message: string) {
  const dataset = datasets.find((dataset) => dataset.id === selectedDataset);
  detail.textContent = dataset ? `${dataset.detail} ${message}` : message;
}

async function ensureSelectedDataset() {
  await invoke<number>("ensure_dataset", { dataset: selectedDataset });
}

async function refreshGroups() {
  groups = await invoke<Group[]>("groups", {
    dataset: selectedDataset,
    search: selectedSearch,
  });
  groupLayouts = buildGroupLayouts(groups);
  totalHeight = groupLayouts.at(-1)?.end ?? 0;
  syncSpacerHeight();
  renderQuickJump();
  scheduleRender();
  await refreshCacheStats();
}

function buildGroupLayouts(groups: Group[]) {
  let top = 0;
  return groups.map((group, groupIndex) => {
    const headerTop = top;
    const rowsTop = headerTop + HEADER_HEIGHT;
    const end = rowsTop + group.row_count * ROW_HEIGHT;
    top = end;
    return { group, groupIndex, headerTop, rowsTop, end };
  });
}

function renderQuickJump() {
  quickJump.innerHTML = "";
  for (const [groupIndex, group] of groups.entries()) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = group.group_string.slice(0, 1) || "#";
    button.title = `${group.group_string} (${group.row_count.toLocaleString()})`;
    button.addEventListener("click", () => {
      scrollVelocity = 0;
      scrollToLogicalTop(groupTop(groupIndex), "smooth");
    });
    quickJump.append(button);
  }
}

function renderGithubScreens() {
  githubScreens.innerHTML = "";
  if (!currentGithubRepo) {
    return;
  }
  for (const screen of GITHUB_SCREENS) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = screen.label;
    button.className = screen.id === selectedDataset ? "selected" : "";
    button.addEventListener("click", async () => {
      selectedDataset = screen.id;
      selectedSearch = "";
      searchBox.value = "";
      resetClientRows();
      scroller.scrollTop = 0;
      renderTabs();
      renderGithubScreens();
      await refreshGroups();
    });
    githubScreens.append(button);
  }
}

function scheduleRender() {
  if (renderQueued) {
    return;
  }
  renderQueued = true;
  window.requestAnimationFrame(() => {
    renderQueued = false;
    renderVisibleItems();
  });
}

function renderVisibleItems() {
  const logicalTop = logicalScrollTop();
  const visible = visibleItems(logicalTop, scroller.clientHeight);
  ensureVisibleRows(visible);

  const fragment = document.createDocumentFragment();
  for (const item of visible) {
    const element = document.createElement("div");
    const displayTop = scroller.scrollTop + item.top - logicalTop;
    element.style.transform = `translate3d(0, ${displayTop}px, 0)`;
    element.style.height = `${item.height}px`;
    element.dataset.key = item.key;
    if (item.kind === "header") {
      const group = groups[item.groupIndex];
      element.className = "virtual-item group-header";
      element.textContent = `${group.group_string || "#"} (${group.row_count.toLocaleString()})`;
    } else {
      const row = rowCache.get(rowKey(item.groupIndex, item.rowIndex));
      const primaryKey = primaryKeyForRow(row);
      const animation = primaryKey
        ? animationByPrimaryKey.get(primaryKey)
        : undefined;
      element.className = `virtual-item row${animation ? ` ${animation}` : ""}`;
      element.innerHTML = renderRow(row);
    }
    fragment.append(element);
  }
  items.replaceChildren(fragment);
  renderDebugHud();
}

function visibleItems(scrollTop: number, viewportHeight: number): VirtualItem[] {
  const start = Math.max(0, scrollTop - ROW_HEIGHT * OVERSCAN_ROWS);
  const end = scrollTop + viewportHeight + ROW_HEIGHT * OVERSCAN_ROWS;
  const output: VirtualItem[] = [];

  for (const layout of groupLayouts) {
    if (layout.end < start) {
      continue;
    }
    if (layout.headerTop > end) {
      break;
    }

    output.push({
      kind: "header",
      key: `h-${layout.groupIndex}`,
      groupIndex: layout.groupIndex,
      top: layout.headerTop,
      height: HEADER_HEIGHT,
    });

    const firstRow = Math.max(
      0,
      Math.floor((start - layout.rowsTop) / ROW_HEIGHT),
    );
    const lastRow = Math.min(
      layout.group.row_count - 1,
      Math.ceil((end - layout.rowsTop) / ROW_HEIGHT),
    );
    for (let rowIndex = firstRow; rowIndex <= lastRow; rowIndex += 1) {
      output.push({
        kind: "row",
        key: rowKey(layout.groupIndex, rowIndex),
        groupIndex: layout.groupIndex,
        rowIndex,
        top: layout.rowsTop + rowIndex * ROW_HEIGHT,
        height: ROW_HEIGHT,
      });
    }
  }

  return output;
}

function ensureVisibleRows(visible: VirtualItem[]) {
  const ranges = new Map<number, { start: number; end: number }>();
  for (const item of visible) {
    if (item.kind !== "row") {
      continue;
    }
    const range = ranges.get(item.groupIndex) ?? {
      start: item.rowIndex,
      end: item.rowIndex + 1,
    };
    range.start = Math.min(range.start, item.rowIndex);
    range.end = Math.max(range.end, item.rowIndex + 1);
    ranges.set(item.groupIndex, range);
  }

  for (const [groupIndex, range] of ranges) {
    ensureRows(groupIndex, range.start, range.end);
  }
}

function ensureRows(groupIndex: number, start: number, end: number) {
  const group = groups[groupIndex];
  if (!group) {
    return;
  }

  const preloadStart = Math.max(0, start - PRELOAD_ROWS);
  const preloadEnd = Math.min(group.row_count, end + PRELOAD_ROWS);
  let windowOffset = Math.floor(preloadStart / WINDOW_SIZE) * WINDOW_SIZE;
  while (windowOffset < preloadEnd) {
    const limit = Math.min(WINDOW_SIZE, group.row_count - windowOffset);
    if (limit > 0 && rangeHasMissingRows(groupIndex, windowOffset, limit)) {
      void loadRows(groupIndex, windowOffset, limit);
    }
    windowOffset += WINDOW_SIZE;
  }
}

function rangeHasMissingRows(groupIndex: number, offset: number, limit: number) {
  for (let rowIndex = offset; rowIndex < offset + limit; rowIndex += 1) {
    if (!rowCache.has(rowKey(groupIndex, rowIndex))) {
      return true;
    }
  }
  return false;
}

async function loadRows(groupIndex: number, offset: number, limit: number) {
  const key = `${selectedDataset}:${groupIndex}:${offset}:${limit}`;
  if (loadingWindows.has(key)) {
    return;
  }

  const datasetAtRequest = selectedDataset;
  loadingWindows.add(key);
  try {
    const rows = await invoke<RowObject[]>("rows", {
      dataset: datasetAtRequest,
      section: groupIndex,
      offset,
      limit,
      search: selectedSearch,
    });
    if (datasetAtRequest !== selectedDataset) {
      return;
    }
    rows.forEach((row, index) => {
      setCachedRow(rowKey(groupIndex, offset + index), row);
    });
    scheduleRender();
    void refreshCacheStats();
  } finally {
    loadingWindows.delete(key);
  }
}

async function applyChange(change: ChangeSet) {
  if (!change.requires_refresh && change.kind !== "cache_invalidated") {
    return;
  }

  for (const row of change.rows) {
    const afterKey = primaryKeyForRow(row.after ?? undefined);
    const beforeKey = primaryKeyForRow(row.before ?? undefined);
    const key = afterKey ?? beforeKey;
    if (!key) {
      continue;
    }
    if (change.kind.includes("delete")) {
      animationByPrimaryKey.set(key, "removing");
    } else if (change.kind.includes("update")) {
      animationByPrimaryKey.set(key, "updating");
      patchCachedRow(key, row.after);
    } else {
      animationByPrimaryKey.set(key, "inserting");
    }
    window.setTimeout(() => {
      animationByPrimaryKey.delete(key);
      scheduleRender();
    }, 700);
  }

  if (change.kind.includes("delete")) {
    scheduleRender();
    window.setTimeout(async () => {
      resetClientRows();
      await refreshGroups();
    }, 220);
  } else {
    resetClientRows();
    await refreshGroups();
  }
}

function setCachedRow(key: string, row: RowObject) {
  if (!rowCache.has(key)) {
    rowCacheOrder.push(key);
  }
  rowCache.set(key, row);
  while (rowCacheOrder.length > MAX_CLIENT_ROW_CACHE) {
    const oldest = rowCacheOrder.shift();
    if (oldest) {
      rowCache.delete(oldest);
    }
  }
}

function resetClientRows() {
  rowCache.clear();
  rowCacheOrder = [];
  loadingWindows.clear();
}

function patchCachedRow(primaryKey: string, nextRow?: RowObject | null) {
  if (!nextRow) {
    return;
  }
  for (const [key, row] of rowCache) {
    if (primaryKeyForRow(row) === primaryKey) {
      rowCache.set(key, nextRow);
    }
  }
}

function renderRow(row?: RowObject) {
  if (!row) {
    return `<div class="skeleton"></div><div class="skeleton short"></div>`;
  }
  if ("kind" in row && "number" in row && "title" in row) {
    return renderGithubRow(row);
  }
  if ("display_name" in row) {
    return `
      <strong>${escapeHtml(String(row.display_name ?? ""))}</strong>
      <span>${escapeHtml(String(row.phone_number ?? ""))} · ${escapeHtml(String(row.email ?? ""))}</span>
    `;
  }
  return `
    <strong>${escapeHtml(String(row.title ?? ""))}</strong>
    <span>${escapeHtml(String(row.artist ?? ""))}</span>
  `;
}

function renderGithubRow(row: RowObject) {
  const kind = String(row.kind ?? "issue");
  const state = String(row.state ?? "open");
  const stateClass = state.toLowerCase().replace(/[^a-z0-9_-]/g, "-");
  const number = String(row.number ?? "");
  const comments = Number(row.comments ?? 0).toLocaleString();
  const author = escapeHtml(String(row.author ?? ""));
  const updated = escapeHtml(String(row.updated_at ?? ""));
  return `
    <div class="github-row">
      <div class="github-title-line">
        <span class="kind-icon ${escapeHtml(kind)}"></span>
        <strong>${escapeHtml(String(row.title ?? ""))}</strong>
        <span class="github-number">#${escapeHtml(number)}</span>
        <span class="state-badge ${escapeHtml(stateClass)}">${escapeHtml(state)}</span>
      </div>
      <div class="github-meta">${githubKindLabel(kind)} by ${author} · ${comments} comments · updated ${updated}</div>
    </div>
  `;
}

function rowKey(groupIndex: number, rowIndex: number) {
  return `${selectedDataset}:${groupIndex}:${rowIndex}`;
}

function groupTop(groupIndex: number) {
  return groupLayouts[groupIndex]?.headerTop ?? 0;
}

function syncSpacerHeight() {
  physicalTotalHeight = Math.min(totalHeight, MAX_SCROLL_SPACER_HEIGHT);
  spacer.style.height = `${physicalTotalHeight}px`;
}

function maxLogicalScrollTop() {
  return Math.max(0, totalHeight - scroller.clientHeight);
}

function maxPhysicalScrollTop() {
  return Math.max(0, physicalTotalHeight - scroller.clientHeight);
}

function logicalScrollTop() {
  const maxLogical = maxLogicalScrollTop();
  const maxPhysical = maxPhysicalScrollTop();
  if (maxLogical <= 0 || maxPhysical <= 0) {
    return 0;
  }
  if (physicalTotalHeight === totalHeight) {
    return scroller.scrollTop;
  }
  return (scroller.scrollTop / maxPhysical) * maxLogical;
}

function logicalToPhysicalScrollTop(logicalTop: number) {
  const maxLogical = maxLogicalScrollTop();
  const maxPhysical = maxPhysicalScrollTop();
  if (maxLogical <= 0 || maxPhysical <= 0) {
    return 0;
  }
  if (physicalTotalHeight === totalHeight) {
    return logicalTop;
  }
  return (logicalTop / maxLogical) * maxPhysical;
}

function scrollToLogicalTop(logicalTop: number, behavior: ScrollBehavior = "auto") {
  scroller.scrollTo({
    top: logicalToPhysicalScrollTop(clamp(logicalTop, 0, maxLogicalScrollTop())),
    behavior,
  });
}

function primaryKeyForRow(row?: RowObject | null) {
  if (!row) {
    return undefined;
  }
  const value = row.id;
  return value == null ? undefined : String(value);
}

function githubKindLabel(kind: string) {
  switch (kind) {
    case "pull_request":
      return "Pull request";
    case "discussion":
      return "Discussion";
    default:
      return "Issue";
  }
}

function githubDetail() {
  if (!currentGithubRepo || !selectedDataset.startsWith("github:")) {
    return undefined;
  }
  return `${currentGithubRepo.full_name} · ${currentGithubRepo.total_items.toLocaleString()} synced items in a per-repo SQLite database`;
}

function searchPlaceholder() {
  return (
    GITHUB_SCREENS.find((screen) => screen.id === selectedDataset)?.placeholder ??
    "Search local SQLite data..."
  );
}

function escapeHtml(value: string) {
  return value.replace(/[&<>"']/g, (character) => {
    switch (character) {
      case "&":
        return "&amp;";
      case "<":
        return "&lt;";
      case ">":
        return "&gt;";
      case '"':
        return "&quot;";
      default:
        return "&#039;";
    }
  });
}

async function refreshCacheStats() {
  const stats = await invoke<CacheStats>("cache_stats");
  rowLimit.value = String(stats.row_limit);
  objectLimit.value = String(stats.object_limit);
  groupLimit.value = String(stats.group_limit);
  cacheStats.textContent = `${stats.rows_cached}/${stats.row_limit} rows · ${stats.objects_cached}/${stats.object_limit} objects · ${stats.groups_cached}/${stats.group_limit} groups`;
}

function startDebugHud() {
  window.requestAnimationFrame(trackFps);
  void refreshDebugMetrics();
}

function trackFps(now: number) {
  fpsFrameCount += 1;
  const elapsed = now - fpsSampleStart;
  if (elapsed >= 500) {
    latestFps = (fpsFrameCount * 1000) / elapsed;
    fpsFrameCount = 0;
    fpsSampleStart = now;
    renderDebugHud();
  }
  window.requestAnimationFrame(trackFps);
}

async function refreshDebugMetrics() {
  try {
    latestDebugMetrics = await invoke<DebugMetrics>("debug_metrics");
    debugStatus.textContent = "live";
  } catch (error) {
    latestDebugMetrics = null;
    debugStatus.textContent = String(error);
  } finally {
    renderDebugHud();
    window.setTimeout(refreshDebugMetrics, 1000);
  }
}

function renderDebugHud() {
  debugFps.textContent = latestFps > 0 ? latestFps.toFixed(0) : "--";
  debugCpu.textContent = latestDebugMetrics
    ? `${latestDebugMetrics.process_cpu_percent.toFixed(1)}%`
    : "--";
  debugMemory.textContent = latestDebugMetrics
    ? formatBytes(latestDebugMetrics.process_memory_bytes)
    : "--";
  debugJsHeap.textContent = formatJsHeap();
  debugDomRows.textContent = items.childElementCount.toLocaleString();
  debugRowCache.textContent = rowCache.size.toLocaleString();
}

function formatJsHeap() {
  const memory = (performance as PerformanceWithMemory).memory;
  if (!memory) {
    return "n/a";
  }
  return `${formatBytes(memory.usedJSHeapSize)} / ${formatBytes(memory.jsHeapSizeLimit)}`;
}

function formatBytes(value: number) {
  if (!Number.isFinite(value) || value <= 0) {
    return "0 B";
  }
  const units = ["B", "KB", "MB", "GB", "TB"];
  let unitIndex = 0;
  let scaled = value;
  while (scaled >= 1024 && unitIndex < units.length - 1) {
    scaled /= 1024;
    unitIndex += 1;
  }
  const digits = scaled >= 100 || unitIndex === 0 ? 0 : 1;
  return `${scaled.toFixed(digits)} ${units[unitIndex]}`;
}

function handleWheel(event: WheelEvent) {
  if (totalHeight <= scroller.clientHeight || event.ctrlKey) {
    return;
  }

  event.preventDefault();
  const delta = normalizedWheelDelta(event);
  scrollVelocity = clamp(
    scrollVelocity + delta * 0.9,
    -MAX_SCROLL_VELOCITY,
    MAX_SCROLL_VELOCITY,
  );
  startMomentum();
}

function normalizedWheelDelta(event: WheelEvent) {
  if (event.deltaMode === WheelEvent.DOM_DELTA_LINE) {
    return event.deltaY * ROW_HEIGHT;
  }
  if (event.deltaMode === WheelEvent.DOM_DELTA_PAGE) {
    return event.deltaY * scroller.clientHeight;
  }
  return event.deltaY;
}

function startMomentum() {
  if (momentumFrame) {
    return;
  }
  lastMomentumTime = performance.now();
  momentumFrame = window.requestAnimationFrame(stepMomentum);
}

function stepMomentum(now: number) {
  const elapsed = Math.min(32, now - lastMomentumTime);
  lastMomentumTime = now;
  const maxScroll = maxLogicalScrollTop();
  const nextScrollTop = clamp(
    logicalScrollTop() + (scrollVelocity * elapsed) / 16.67,
    0,
    maxScroll,
  );

  if (nextScrollTop <= 0 || nextScrollTop >= maxScroll) {
    scrollVelocity = 0;
  }
  scrollToLogicalTop(nextScrollTop);
  scheduleRender();

  scrollVelocity *= Math.pow(MOMENTUM_FRICTION, elapsed / 16.67);
  if (Math.abs(scrollVelocity) > 0.35) {
    momentumFrame = window.requestAnimationFrame(stepMomentum);
  } else {
    momentumFrame = 0;
    scrollVelocity = 0;
  }
}

function clamp(value: number, min: number, max: number) {
  return Math.min(max, Math.max(min, value));
}

scroller.addEventListener("scroll", scheduleRender, { passive: true });
scroller.addEventListener("wheel", handleWheel, { passive: false });
window.addEventListener("resize", () => {
  syncSpacerHeight();
  scheduleRender();
});

addRow.addEventListener("click", async () => {
  if (selectedDataset.startsWith("github:")) {
    return;
  }
  await ensureSelectedDataset();
  await invoke("add_sample_item", { dataset: selectedDataset });
});

reseed.addEventListener("click", async () => {
  if (selectedDataset.startsWith("github:")) {
    githubStatus.textContent = "Use Sync GitHub repo to refresh this data.";
    return;
  }
  resetClientRows();
  setBusyDetail("Reseeding SQLite data...");
  await invoke("reseed_dataset", { dataset: selectedDataset });
  await refreshGroups();
});

applyCache.addEventListener("click", async () => {
  await invoke("set_cache_config", {
    rowLimit: Number(rowLimit.value),
    objectLimit: Number(objectLimit.value),
    groupLimit: Number(groupLimit.value),
  });
  await refreshCacheStats();
});

searchBox.addEventListener("input", () => {
  window.clearTimeout(searchTimer);
  searchTimer = window.setTimeout(async () => {
    selectedSearch = searchBox.value.trim();
    resetClientRows();
    scroller.scrollTop = 0;
    await refreshGroups();
  }, 180);
});

syncGithub.addEventListener("click", async () => {
  const repo = githubRepo.value.trim();
  if (!repo) {
    githubStatus.textContent = "Enter owner/repo or a GitHub repo URL.";
    return;
  }
  syncGithub.disabled = true;
  githubStatus.textContent = "Syncing repo into local SQLite...";
  try {
    currentGithubRepo = await invoke<GithubSyncSummary>("sync_github_repo", {
      repo,
      token: githubToken.value.trim() || null,
    });
    selectedDataset = "github:issues";
    selectedSearch = "";
    searchBox.value = "";
    resetClientRows();
    scroller.scrollTop = 0;
    githubStatus.textContent = `${currentGithubRepo.full_name}: ${currentGithubRepo.issues} issues, ${currentGithubRepo.pull_requests} PRs, ${currentGithubRepo.discussions} discussions${currentGithubRepo.discussions_skipped ? " (token required for discussions)" : ""}`;
    renderTabs();
    renderGithubScreens();
    await refreshGroups();
  } catch (error) {
    githubStatus.textContent = String(error);
  } finally {
    syncGithub.disabled = false;
  }
});

void boot();
