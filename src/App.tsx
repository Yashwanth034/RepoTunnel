import { Suspense, lazy, startTransition, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import AppHeader from "./components/AppHeader";
import AppErrorBoundary from "./components/AppErrorBoundary";
import AppSidebar, { type AppView } from "./components/AppSidebar";
import PendingChangeReview from "./components/PendingChangeReview";
import ChatConnectionPanel from "./components/ChatConnectionPanel";
import ConfirmationDialog from "./components/ConfirmationDialog";
import GatewayPanel from "./components/GatewayPanel";
import HelpPanel from "./components/HelpPanel";
import HttpsSetupGuide from "./components/HttpsSetupGuide";
import SecureMcpTunnelGuide from "./components/SecureMcpTunnelGuide";
import HomeWorkspace from "./components/HomeWorkspace";
import HomeFeatureDialog from "./components/HomeFeatureDialog";
import NewProjectDialog from "./components/NewProjectDialog";
import ProjectSetupPanel from "./components/ProjectSetupPanel";
import ProjectMemoryPanel from "./components/ProjectMemoryPanel";
import ProjectRail from "./components/ProjectRail";
import WindowChrome from "./components/WindowChrome";
import ProjectOverviewPanel from "./components/ProjectOverviewPanel";
import PublicTunnelPanel from "./components/PublicTunnelPanel";
import WorkspaceList from "./components/WorkspaceList";
import type { EditorDocument, EditorRevealLocation, EditorSelectionContext } from "./components/WorkspaceEditor";
import type { EditorProblem } from "./components/DeveloperDock";
import WorkspaceProductivity from "./components/WorkspaceProductivity";
import { markMissingEditorFile, reconcileEditorFileChecks } from "./lib/editorSync";
import { coalesceAsync, mapBounded } from "./lib/asyncWork";
import { restoreEditorDocuments, type SavedEditorTab } from "./lib/editorSessionRestore";
import { useVisibleViewRefresh } from "./lib/visibleViewRefresh";
import { useWorkspaceHealthPolling } from "./lib/workspaceHealthPolling";
import { useProjectGitStatus } from "./lib/projectGitStatus";
import { useProjectHistory } from "./lib/projectHistory";
import {
  getFileInfo,
  openWorkspacePathLocal,
  previewWorkspaceImage,
  readFile,
  saveEditorFile,
} from "./lib/filesystem";
import {
  addWorkspace,
  checkForUpdates,
  createProject,
  approveChange,
  createCheckpoint,
  clearVersionHistory,
  getAiAccessStatus,
  getChatConnectionStatus,
  installOfficialTunnelClient,
  getGatewayStatus,
  getModelHub,
  getWorkspaceHealth,
  getActivityTimeline,
  getGitStatus,
  getPublicTunnelStatus,
  getVersionTimeline,
  listChanges,
  listWorkspaces,
  restoreVersion,
  runSafetyScan,
  rejectChange,
  removeWorkspace,
  relocateWorkspace,
  restartPublicTunnel,
  provisionDirectHttpsCertificate,
  clearPublicTunnel,
  revokeMcpAccess,
  configurePublicTunnel,
  selectWorkspace,
  startChatConnection,
  startGateway,
  stopChatConnection,
  pauseChatConnection,
  resumeChatConnection,
  rememberChatConnection,
  stopGateway,
  setAiAccessPaused,
  updateWorkspaceAccess,
  updateWorkspaceChangePolicy,
  updateWorkspaceCommandPolicy,
} from "./lib/backend";
import type {
  ActivityTimeline,
  ChangeRecord,
  CheckpointSummary,
  ChatConnectionStatus,
  CommandPolicy,
  DirectoryEntry,
  GatewayStatus,
  HomeContextErrorInput,
  HomeContextTextInput,
  ModelHubSnapshot,
  PublicTunnelProvider,
  PublicTunnelStatus,
  SafetyScanResult,
  Workspace,
  WorkspaceAccessMode,
  WorkspaceChangePolicy,
  VersionTimeline,
} from "./types";

// Keep heavyweight, non-home views out of the initial app/modulepreload graph.
// Module-level lazy identities are stable across navigation and editor edits.
const WorkspaceEditor = lazy(() => import("./components/WorkspaceEditor"));
const VideoPanel = lazy(() => import("./components/VideoPanel"));
const ProductionPanel = lazy(() => import("./components/ProductionPanel"));
const AgentsPanel = lazy(() => import("./components/AgentsPanel"));
const TeamPanel = lazy(() => import("./components/TeamPanel"));
const RemoteMachinesPanel = lazy(() => import("./components/RemoteMachinesPanel"));
const PhonePanel = lazy(() => import("./components/PhonePanel"));
const ExecutionPanel = lazy(() => import("./components/ExecutionPanel"));
const GitPanel = lazy(() => import("./components/GitPanel"));
const WorkflowPanel = lazy(() => import("./components/WorkflowPanel"));
const ModelHub = lazy(() => import("./components/ModelHub"));
const ChangeHistoryPanel = lazy(() => import("./components/ChangeHistoryPanel"));
const CheckpointManager = lazy(() => import("./components/CheckpointManager"));

const initialStatus: GatewayStatus = {
  running: false,
  port: null,
  workspaceCount: 0,
};


const initialPublicTunnelStatus: PublicTunnelStatus = {
  configured: false,
  provider: "ngrok",
  providerAvailable: true,
  cloudflaredAvailable: false,
  cloudflareOriginPort: 43182,
  directHttpsPort: 43183,
  directHttpChallengePort: 43184,
  certbotAvailable: false,
  certbotVersion: null,
  tlsTrusted: false,
  publicReachable: false,
  localReady: false,
  running: false,
  ready: false,
  publicUrl: null,
  mcpUrl: null,
  autoStart: false,
  requestCount: 0,
  lastRemoteRequestAt: null,
  usageLabel: "0 authenticated MCP requests this launch",
  usageUrl: "https://dashboard.ngrok.com/usage",
  originPort: null,
  message: null,
};

const initialConnectionStatus: ChatConnectionStatus = {
  paused: false,
  remembered: false,
  rememberSupported: false,
  clientAvailable: false,
  clientVersion: null,
  running: false,
  ready: false,
  tunnelId: null,
  adminUrl: null,
  message: null,
};

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function editorKey(workspaceId: string, path: string): string {
  return `${workspaceId}:${path}`;
}

function fileExtension(path: string): string {
  const name = path.split("/").pop() ?? path;
  const index = name.lastIndexOf(".");
  return index < 0 ? "" : name.slice(index + 1).toLowerCase();
}

function editorLanguage(path: string): string {
  const ext = fileExtension(path);
  const languages: Record<string, string> = {
    js: "javascript", mjs: "javascript", cjs: "javascript",
    ts: "typescript", tsx: "tsx", jsx: "jsx",
    py: "python", rs: "rust", html: "html", htm: "html",
    css: "css", scss: "css", sass: "css", less: "css",
    json: "json", md: "markdown", mdx: "markdown",
    yaml: "yaml", yml: "yaml", toml: "toml", sql: "sql",
    sh: "shell", bash: "shell", zsh: "shell", txt: "text",
  };
  return languages[ext] ?? "text";
}

function isImageFile(path: string): boolean {
  return ["png", "jpg", "jpeg", "gif", "webp", "bmp"].includes(fileExtension(path));
}

function isKnownBinary(path: string): boolean {
  return [
    "pdf", "zip", "gz", "tar", "7z", "rar", "exe", "dll", "so", "dylib",
    "bin", "class", "jar", "wasm", "mp3", "wav", "ogg", "mp4", "mov", "avi",
    "woff", "woff2", "ttf", "otf", "ico", "psd", "sqlite", "db",
  ].includes(fileExtension(path));
}

const EDITOR_SESSION_KEY = "repotunnel.editorSession.v1";
const MAX_RESTORED_TABS = 16;
const MAX_DRAFT_BYTES = 700 * 1024;
const EDITOR_RECENT_PREFIX = "repotunnel.editorRecent.";
function rememberRecentEditorFile(workspaceId: string, path: string) {
  try {
    const key = `${EDITOR_RECENT_PREFIX}${workspaceId}`;
    const parsed = JSON.parse(window.localStorage.getItem(key) ?? "[]");
    const current = Array.isArray(parsed) ? parsed.filter((item): item is string => typeof item === "string") : [];
    const next = [path, ...current.filter((item) => item !== path)].slice(0, 40);
    window.localStorage.setItem(key, JSON.stringify(next));
  } catch {
    // Recent-file history is convenience-only.
  }
}

type PersistedEditorSession = {
  tabs: SavedEditorTab[];
  activeKey: string | null;
  secondaryKey: string | null;
};

async function loadEditorDocument(workspace: Workspace, entry: DirectoryEntry): Promise<EditorDocument> {
  const key = editorKey(workspace.id, entry.path);
  const info = await getFileInfo(workspace.id, entry.path);
  if (info.kind !== "file") throw new Error("Only regular project files can be opened in the editor.");
  const size = info.size ?? entry.size ?? 0;

  if (isImageFile(entry.path)) {
    const image = await previewWorkspaceImage(workspace.id, entry.path);
    return {
      key, workspaceId: workspace.id, workspaceName: workspace.name, path: entry.path, name: entry.name,
      kind: "image", language: "image", content: "", savedContent: "", size: image.size,
      modifiedAt: info.modifiedAt, imageDataUrl: `data:${image.mimeType};base64,${image.dataBase64}`,
      dirty: false, externalContent: null, externalModifiedAt: null, conflict: false,
      externalDeleted: false, updatedExternally: false, readonly: workspace.accessMode === "readOnly",
    };
  }

  if (isKnownBinary(entry.path) || size > 2 * 1024 * 1024) {
    return {
      key, workspaceId: workspace.id, workspaceName: workspace.name, path: entry.path, name: entry.name,
      kind: "binary", language: "binary", content: "", savedContent: "", size,
      modifiedAt: info.modifiedAt, imageDataUrl: null, dirty: false, externalContent: null,
      externalModifiedAt: null, conflict: false, externalDeleted: false, updatedExternally: false,
      readonly: workspace.accessMode === "readOnly",
    };
  }

  try {
    const file = await readFile(workspace.id, entry.path);
    return {
      key, workspaceId: workspace.id, workspaceName: workspace.name, path: entry.path, name: entry.name,
      kind: "text", language: editorLanguage(entry.path), content: file.content, savedContent: file.content,
      size: file.size, modifiedAt: file.modifiedAt, imageDataUrl: null, dirty: false,
      externalContent: null, externalModifiedAt: null, conflict: false, externalDeleted: false,
      updatedExternally: false, readonly: workspace.accessMode === "readOnly",
    };
  } catch (error) {
    const message = errorMessage(error);
    if (!/utf-?8|binary|text file/i.test(message)) throw error;
    return {
      key, workspaceId: workspace.id, workspaceName: workspace.name, path: entry.path, name: entry.name,
      kind: "binary", language: "binary", content: "", savedContent: "", size,
      modifiedAt: info.modifiedAt, imageDataUrl: null, dirty: false, externalContent: null,
      externalModifiedAt: null, conflict: false, externalDeleted: false, updatedExternally: false,
      readonly: workspace.accessMode === "readOnly",
    };
  }
}

function App() {
  const [activeView, setActiveView] = useState<AppView>("overview");
  const [workspaces, setWorkspaces] = useState<Workspace[]>([]);
  const [selectedWorkspaceId, setSelectedWorkspaceId] = useState<string | null>(null);
  const [agentsWorkspaceId, setAgentsWorkspaceId] = useState<string | null>(null);
  const [teamWorkspaceId, setTeamWorkspaceId] = useState<string | null>(null);
  const [changes, setChanges] = useState<ChangeRecord[]>([]);
  const { versionTimeline, activityTimeline, refresh: refreshProjectHistory,
    refreshVersions: refreshProjectVersions, refreshActivity: refreshProjectActivity } =
    useProjectHistory(selectedWorkspaceId, getVersionTimeline, getActivityTimeline);
  const [versionBusy, setVersionBusy] = useState(false);
  const [gatewayStatus, setGatewayStatus] = useState<GatewayStatus>(initialStatus);
  const [connectionStatus, setConnectionStatus] = useState<ChatConnectionStatus>(
    initialConnectionStatus,
  );
  const [publicTunnelStatus, setPublicTunnelStatus] = useState<PublicTunnelStatus>(initialPublicTunnelStatus);
  const [modelHub, setModelHub] = useState<ModelHubSnapshot | null>(null);
  const [modelHubLoading, setModelHubLoading] = useState(true);
  const [publicTunnelBusy, setPublicTunnelBusy] = useState(false);
  const [loading, setLoading] = useState(true);
  const [adding, setAdding] = useState(false);
  const [gatewayBusy, setGatewayBusy] = useState(false);
  const [connectionBusy, setConnectionBusy] = useState(false);
  const [workspaceToRemove, setWorkspaceToRemove] = useState<Workspace | null>(null);
  const [removingId, setRemovingId] = useState<string | null>(null);
  const [updatingId, setUpdatingId] = useState<string | null>(null);
  const [changeBusyId, setChangeBusyId] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [focusMode, setFocusMode] = useState(false);
  const { health: workspaceHealth, refresh: refreshWorkspaceHealth, update: updateWorkspaceHealth } =
    useWorkspaceHealthPolling(workspaces, getWorkspaceHealth);
  const [relocatingWorkspaceId, setRelocatingWorkspaceId] = useState<string | null>(null);
  const [pendingWorkspaceSelection, setPendingWorkspaceSelection] = useState<string | null>(null);
  const [showNewProject, setShowNewProject] = useState(false);
  const [creatingProject, setCreatingProject] = useState(false);
  const [confirmStopGateway, setConfirmStopGateway] = useState(false);
  const [confirmForgetPublicTunnel, setConfirmForgetPublicTunnel] = useState(false);
  const [confirmRevokeMcpAccess, setConfirmRevokeMcpAccess] = useState(false);
  const [aiAccessPaused, setAiAccessPausedState] = useState(false);
  const [checkpointBusy, setCheckpointBusy] = useState(false);
  const [safetyBusy, setSafetyBusy] = useState(false);
  const [aiAccessBusy, setAiAccessBusy] = useState(false);
  const [checkpointResult, setCheckpointResult] = useState<CheckpointSummary | null>(null);
  const [safetyScanResult, setSafetyScanResult] = useState<SafetyScanResult | null>(null);
  const [editorTabs, setEditorTabs] = useState<EditorDocument[]>([]);
  const [activeEditorKey, setActiveEditorKey] = useState<string | null>(null);
  const [editorSavingKey, setEditorSavingKey] = useState<string | null>(null);
  const [projectTreeRefreshToken, setProjectTreeRefreshToken] = useState(0);
  const { status: gitStatus, refresh: refreshGitStatus } =
    useProjectGitStatus(selectedWorkspaceId, getGitStatus);
  const [editorRevealLocation, setEditorRevealLocation] = useState<EditorRevealLocation | null>(null);
  const [editorSelectionContext, setEditorSelectionContext] = useState<EditorSelectionContext | null>(null);
  const [editorProblems, setEditorProblems] = useState<EditorProblem[]>([]);
  const [secondaryEditorKey, setSecondaryEditorKey] = useState<string | null>(null);
  const [closedEditorTabs, setClosedEditorTabs] = useState<Array<{ workspaceId: string; path: string }>>([]);
  const editorTabsRef = useRef<EditorDocument[]>([]);
  const editorSavingKeyRef = useRef<string | null>(null);
  const editorSessionRestoredRef = useRef(false);

  const pendingCount = useMemo(
    () => changes.filter((change) => change.status === "pending").length,
    [changes],
  );

  const activeEditorDocument = useMemo(
    () => editorTabs.find((tab) => tab.key === activeEditorKey) ?? null,
    [editorTabs, activeEditorKey],
  );

  const homeCurrentFile = useMemo<HomeContextTextInput | null>(() => {
    if (!activeEditorDocument || activeEditorDocument.workspaceId !== selectedWorkspaceId || activeEditorDocument.kind !== "text") return null;
    return { path: activeEditorDocument.path, content: activeEditorDocument.content };
  }, [activeEditorDocument, selectedWorkspaceId]);

  const homeSelection = useMemo<HomeContextTextInput | null>(() => {
    if (!editorSelectionContext || editorSelectionContext.workspaceId !== selectedWorkspaceId) return null;
    if (!activeEditorDocument || activeEditorDocument.path !== editorSelectionContext.path) return null;
    return { path: editorSelectionContext.path, content: editorSelectionContext.content };
  }, [editorSelectionContext, selectedWorkspaceId, activeEditorDocument?.path]);

  const homeErrors = useMemo<HomeContextErrorInput[]>(() => {
    if (!activeEditorDocument || activeEditorDocument.workspaceId !== selectedWorkspaceId) return [];
    return editorProblems.slice(0, 30).map((problem) => ({
      path: problem.path || null,
      line: problem.line || null,
      column: problem.column || null,
      message: problem.message,
      source: problem.source,
    }));
  }, [editorProblems, activeEditorDocument?.workspaceId, selectedWorkspaceId]);

  const workspacePathById = useMemo(
    () => Object.fromEntries(workspaces.map((workspace) => [workspace.id, workspace.path])),
    [workspaces],
  );

  useEffect(() => {
    editorTabsRef.current = editorTabs;
  }, [editorTabs]);

  useEffect(() => {
    editorSavingKeyRef.current = editorSavingKey;
  }, [editorSavingKey]);

  const handleExecutionError = useCallback((message: string) => {
    setNotice(`Command execution: ${message}`);
  }, []);

  const refreshPendingChanges = useCallback(async () => {
    setChanges(await listChanges(undefined, 100));
  }, []);

  const refreshChanges = useCallback(async () => {
    await refreshPendingChanges();
    await refreshProjectHistory();
  }, [refreshPendingChanges, refreshProjectHistory]);

  const refresh = useCallback(async () => {
    const [savedWorkspaces, status, publicStatus, chatStatus, savedChanges, aiStatus] = await Promise.all([
      listWorkspaces(),
      getGatewayStatus(),
      getPublicTunnelStatus(),
      getChatConnectionStatus(),
      listChanges(undefined, 100),
      getAiAccessStatus(),
    ]);
    setWorkspaces(savedWorkspaces);
    setGatewayStatus(status);
    setPublicTunnelStatus(publicStatus);
    setConnectionStatus(chatStatus);
    setChanges(savedChanges);
    setAiAccessPausedState(aiStatus.paused);
  }, []);

  const refreshModelHub = useCallback(async (showLoading = true) => {
    if (showLoading) setModelHubLoading(true);
    try {
      setModelHub(await getModelHub());
    } catch {
      // Keep the last known local-model snapshot during a transient runtime restart.
    } finally {
      if (showLoading) setModelHubLoading(false);
    }
  }, []);

  const syncEditorFiles = useMemo(() => coalesceAsync(async () => {
    const tabs = editorTabsRef.current;
    if (tabs.length === 0) return;

    // Limit file metadata/content IPC fanout when many editor tabs are open.
    const updates = await mapBounded(tabs, async (tab): Promise<EditorDocument> => {
      if (editorSavingKeyRef.current === tab.key) return tab;
      try {
        const info = await getFileInfo(tab.workspaceId, tab.path);
        if (info.kind !== "file") return markMissingEditorFile(tab);
        if (info.modifiedAt === tab.modifiedAt && !tab.externalDeleted) return tab;

        if (tab.kind === "image") {
          const image = await previewWorkspaceImage(tab.workspaceId, tab.path);
          return {
            ...tab,
            size: image.size,
            modifiedAt: info.modifiedAt,
            imageDataUrl: `data:${image.mimeType};base64,${image.dataBase64}`,
            externalDeleted: false,
            updatedExternally: true,
          };
        }
        if (tab.kind === "binary") {
          return { ...tab, size: info.size ?? tab.size, modifiedAt: info.modifiedAt, externalDeleted: false };
        }

        const remote = await readFile(tab.workspaceId, tab.path);
        if (remote.content === tab.savedContent) {
          return { ...tab, size: remote.size, modifiedAt: remote.modifiedAt, externalDeleted: false };
        }
        if (tab.dirty && remote.content !== tab.content) {
          return {
            ...tab,
            size: remote.size,
            modifiedAt: remote.modifiedAt,
            externalContent: remote.content,
            externalModifiedAt: remote.modifiedAt,
            conflict: true,
            externalDeleted: false,
          };
        }
        return {
          ...tab,
          content: remote.content,
          savedContent: remote.content,
          size: remote.size,
          modifiedAt: remote.modifiedAt,
          dirty: false,
          externalContent: null,
          externalModifiedAt: null,
          conflict: false,
          externalDeleted: false,
          updatedExternally: true,
        };
      } catch {
        return markMissingEditorFile(tab);
      }
    }, 4);

    setEditorTabs((current) => reconcileEditorFileChecks(current, tabs, updates));
  }), []);

  useEffect(() => {
    setLoading(true);
    refresh()
      .catch((error) => setNotice(`RepoTunnel could not initialize: ${errorMessage(error)}`))
      .finally(() => setLoading(false));
  }, [refresh]);

  useEffect(() => {
    let active = true;
    const check = () => {
      checkForUpdates(false)
        .then((status) => {
          if (active && status.shouldNotify && status.update) {
            setNotice(`RepoTunnel ${status.update.version} is available. Open Settings to update.`);
          }
        })
        .catch(() => undefined);
    };
    check();
    const timer = window.setInterval(check, 6 * 60 * 60 * 1000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, []);

  // Model discovery is only needed on the Model Hub screen. The Home shell
  // does not display it, so avoid scanning runtimes every 10s in the idle UI.
  useVisibleViewRefresh(
    activeView === "models",
    () => refreshModelHub(true),
    () => refreshModelHub(false),
    10_000,
  );

  useEffect(() => {
    if (!notice) return;

    const timer = window.setTimeout(() => setNotice(null), 3800);
    return () => window.clearTimeout(timer);
  }, [notice]);

  useEffect(() => {
    function handleAppShortcuts(event: KeyboardEvent) {
      if (!(event.ctrlKey || event.metaKey)) return;
      if (event.key === "+" || event.key === "=" || event.key === "-" || event.key === "0") {
        event.preventDefault();
        return;
      }
      if (event.shiftKey && event.key === "Enter") {
        event.preventDefault();
        setFocusMode((current) => !current);
      }
    }
    function blockDesktopZoomWheel(event: WheelEvent) {
      if (event.ctrlKey || event.metaKey) event.preventDefault();
    }

    window.addEventListener("keydown", handleAppShortcuts, true);
    window.addEventListener("wheel", blockDesktopZoomWheel, { capture: true, passive: false });
    return () => {
      window.removeEventListener("keydown", handleAppShortcuts, true);
      window.removeEventListener("wheel", blockDesktopZoomWheel, true);
    };
  }, []);

  useEffect(() => {
    if (workspaces.length === 0) {
      setSelectedWorkspaceId(null);
      setAgentsWorkspaceId(null);
      setTeamWorkspaceId(null);
      return;
    }

    const firstWorkspaceId = workspaces[0]?.id ?? null;
    const isValidWorkspace = (workspaceId: string | null) =>
      Boolean(workspaceId && workspaces.some((workspace) => workspace.id === workspaceId));

    setSelectedWorkspaceId((current) => (isValidWorkspace(current) ? current : null));
    setAgentsWorkspaceId((current) => (isValidWorkspace(current) ? current : firstWorkspaceId));
    setTeamWorkspaceId((current) => (isValidWorkspace(current) ? current : firstWorkspaceId));
  }, [workspaces]);

  useEffect(() => {
    if (loading || editorSessionRestoredRef.current) return;

    let session: PersistedEditorSession | null = null;
    try {
      const raw = window.localStorage.getItem(EDITOR_SESSION_KEY);
      if (raw) session = JSON.parse(raw) as PersistedEditorSession;
    } catch {
      window.localStorage.removeItem(EDITOR_SESSION_KEY);
    }
    if (!session || !Array.isArray(session.tabs) || session.tabs.length === 0) {
      editorSessionRestoredRef.current = true;
      return;
    }

    let cancelled = false;
    async function restoreSession() {
      // Each tab load validates file type/access itself. Avoid a duplicate
      // metadata read and restore at most four tabs concurrently, in order.
      const restored = await restoreEditorDocuments(
        session!.tabs,
        workspaces,
        (workspace, path) => loadEditorDocument(workspace, {
          name: path.split("/").pop() ?? path,
          path, kind: "file", size: null, modifiedAt: null,
        }),
        MAX_RESTORED_TABS,
      );
      if (cancelled) return;
      editorSessionRestoredRef.current = true;
      // A user may have opened a file while restore was reading from disk.
      // Never overwrite their newly opened tab or in-progress edits.
      if (editorTabsRef.current.length > 0) return;
      if (restored.length === 0) {
        window.localStorage.removeItem(EDITOR_SESSION_KEY);
        return;
      }
      const keys = new Set(restored.map((tab) => tab.key));
      const activeKey = session!.activeKey && keys.has(session!.activeKey) ? session!.activeKey : restored[restored.length - 1].key;
      const secondaryKey = session!.secondaryKey && keys.has(session!.secondaryKey) && session!.secondaryKey !== activeKey ? session!.secondaryKey : null;
      setEditorTabs(restored);
      setActiveEditorKey(activeKey);
      setSecondaryEditorKey(secondaryKey);
      const activeTab = restored.find((tab) => tab.key === activeKey) ?? restored[0];
      setSelectedWorkspaceId(activeTab.workspaceId);
      setActiveView("editor");
    }
    void restoreSession();
    return () => { cancelled = true; };
  }, [loading, workspaces]);

  useEffect(() => {
    if (!editorSessionRestoredRef.current) return;
    // Persist drafts after a short idle window instead of serializing large files
    // synchronously on every keystroke. This keeps typing independent from storage I/O.
    const timer = window.setTimeout(() => {
      const persisted: PersistedEditorSession = {
        tabs: editorTabs.slice(0, MAX_RESTORED_TABS).map((tab) => {
          const keepDraft = tab.kind === "text" && tab.dirty && new Blob([tab.content]).size <= MAX_DRAFT_BYTES;
          return {
            workspaceId: tab.workspaceId,
            path: tab.path,
            dirty: keepDraft,
            draftContent: keepDraft ? tab.content : undefined,
            savedContent: keepDraft ? tab.savedContent : undefined,
          };
        }),
        activeKey: activeEditorKey,
        secondaryKey: secondaryEditorKey,
      };
      try {
        if (persisted.tabs.length === 0) window.localStorage.removeItem(EDITOR_SESSION_KEY);
        else window.localStorage.setItem(EDITOR_SESSION_KEY, JSON.stringify(persisted));
      } catch {
        // Storage quotas should not interfere with editing; fall back to restoring file paths next time.
        try {
          const lightweight = { ...persisted, tabs: persisted.tabs.map((tab) => ({ workspaceId: tab.workspaceId, path: tab.path, dirty: false })) };
          window.localStorage.setItem(EDITOR_SESSION_KEY, JSON.stringify(lightweight));
        } catch {
          // Ignore unavailable local storage.
        }
      }
    }, 320);
    return () => window.clearTimeout(timer);
  }, [editorTabs, activeEditorKey, secondaryEditorKey]);

  useEffect(() => {
    if (activeView !== "changes") return;
    void refreshProjectHistory()
      .catch((error) => setNotice(`Could not load history: ${errorMessage(error)}`));
  }, [activeView, refreshProjectHistory]);

  useEffect(() => {
    if (activeView !== "git" && activeView !== "editor") return;
    void refreshGitStatus();
    if (!selectedWorkspaceId) return;
    const intervalMs = activeView === "git" ? 3000 : 10_000;
    const timer = window.setInterval(() => void refreshGitStatus(), intervalMs);
    return () => window.clearInterval(timer);
  }, [activeView, selectedWorkspaceId, refreshGitStatus]);

  useEffect(() => {
    if (!connectionStatus.running) return;

    const timer = window.setInterval(() => {
      getChatConnectionStatus().then(setConnectionStatus).catch(() => undefined);
    }, 5000);

    return () => window.clearInterval(timer);
  }, [connectionStatus.running, connectionStatus.ready]);

  useEffect(() => {
    if (!publicTunnelStatus.configured) return;
    let polling = false;
    const poll = () => {
      if (polling) return;
      polling = true;
      getPublicTunnelStatus()
        .then(setPublicTunnelStatus)
        .catch(() => undefined)
        .finally(() => { polling = false; });
    };
    const timer = window.setInterval(poll, 4000);
    return () => window.clearInterval(timer);
  }, [publicTunnelStatus.configured]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    let timer: number | null = null;
    let refreshRunning = false;
    let refreshQueued = false;

    const refreshAfterChange = async () => {
      if (disposed) return;
      if (refreshRunning) {
        refreshQueued = true;
        return;
      }
      refreshRunning = true;
      try {
        await refreshPendingChanges().catch(() => undefined);
        if (activeView === "changes" && selectedWorkspaceId) {
          await refreshProjectHistory().catch(() => undefined);
        }
        if (editorTabsRef.current.length > 0) {
          await syncEditorFiles().catch(() => undefined);
        }
        if (activeView === "git" || activeView === "editor") {
          await refreshGitStatus().catch(() => undefined);
        }
        setProjectTreeRefreshToken((current) => current + 1);
      } finally {
        refreshRunning = false;
        if (refreshQueued && !disposed) {
          refreshQueued = false;
          timer = window.setTimeout(() => {
            timer = null;
            void refreshAfterChange();
          }, 500);
        }
      }
    };

    listen("repotunnel://changes-updated", () => {
      if (disposed) return;
      if (timer !== null) window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        timer = null;
        void refreshAfterChange();
      }, 500);
    })
      .then((stopListening) => {
        if (disposed) stopListening();
        else unlisten = stopListening;
      })
      .catch(() => undefined);

    return () => {
      disposed = true;
      if (timer !== null) window.clearTimeout(timer);
      unlisten?.();
    };
  }, [activeView, selectedWorkspaceId, refreshPendingChanges, refreshProjectHistory, syncEditorFiles, refreshGitStatus]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    let timer: number | null = null;
    let refreshRunning = false;

    const refreshActivity = async () => {
      if (disposed || activeView !== "changes" || !selectedWorkspaceId || refreshRunning) return;
      refreshRunning = true;
      try {
        await refreshProjectActivity();
      } catch {
        // Keep the last successful history snapshot during active AI work.
      } finally {
        refreshRunning = false;
      }
    };

    listen("repotunnel://activity-updated", () => {
      if (disposed || activeView !== "changes" || !selectedWorkspaceId) return;
      if (timer !== null) window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        timer = null;
        void refreshActivity();
      }, 700);
    })
      .then((stopListening) => {
        if (disposed) stopListening();
        else unlisten = stopListening;
      })
      .catch(() => undefined);

    return () => {
      disposed = true;
      if (timer !== null) window.clearTimeout(timer);
      unlisten?.();
    };
  }, [activeView, selectedWorkspaceId, refreshProjectActivity]);

  useEffect(() => {
    if (!gatewayStatus.running) return;

    const timer = window.setInterval(() => {
      refreshPendingChanges().catch(() => undefined);
    }, 10_000);

    return () => window.clearInterval(timer);
  }, [gatewayStatus.running, refreshPendingChanges]);

  useEffect(() => {
    if (editorTabs.length === 0) return;
    const timer = window.setInterval(() => {
      syncEditorFiles().catch(() => undefined);
    }, 3500);
    return () => window.clearInterval(timer);
  }, [editorTabs.length, syncEditorFiles]);

  async function handleAddWorkspace() {
    setNotice(null);
    setAdding(true);

    try {
      const selected = await selectWorkspace();
      if (!selected) return;
      await addWorkspace(selected);
      await refresh();
      setActiveView("projects");
    } catch (error) {
      setNotice(`Could not add that project: ${errorMessage(error)}`);
    } finally {
      setAdding(false);
    }
  }

  async function handleCreateProject(name: string) {
    setNotice(null);
    setCreatingProject(true);
    try {
      const workspace = await createProject(name);
      await refresh();
      setSelectedWorkspaceId(workspace.id);
      setShowNewProject(false);
      setActiveView("projects");
      setNotice(`Created ${workspace.name}. The project is ready for AI work.`);
    } catch (error) {
      setNotice(`Could not create that project: ${errorMessage(error)}`);
      throw error;
    } finally {
      setCreatingProject(false);
    }
  }

  async function handleRelocateWorkspace(workspace: Workspace) {
    setNotice(null);
    setRelocatingWorkspaceId(workspace.id);
    try {
      const selected = await selectWorkspace();
      if (!selected) return;
      const updated = await relocateWorkspace(workspace.id, selected);
      replaceWorkspace(updated);
      setProjectTreeRefreshToken((current) => current + 1);
      setNotice(`Project path repaired: ${updated.name}.`);
      await refreshWorkspaceHealth();
      await syncEditorFiles().catch(() => undefined);
    } catch (error) {
      setNotice(`Could not repair that project path: ${errorMessage(error)}`);
    } finally {
      setRelocatingWorkspaceId(null);
    }
  }

  async function handleWorkspaceHealthRetry(workspaceId: string) {
    try {
      const health = await getWorkspaceHealth(workspaceId);
      updateWorkspaceHealth(workspaceId, health);
      setNotice(health.available ? "Project folder is available again." : (health.message ?? "Project folder is still unavailable."));
      if (health.available) setProjectTreeRefreshToken((current) => current + 1);
    } catch (error) {
      setNotice(`Could not recheck that project: ${errorMessage(error)}`);
    }
  }

  async function confirmWorkspaceRemoval() {
    if (!workspaceToRemove) return;

    setNotice(null);
    setRemovingId(workspaceToRemove.id);

    try {
      const removedWorkspaceId = workspaceToRemove.id;
      const updated = await removeWorkspace(removedWorkspaceId);
      setWorkspaces(updated);
      setEditorTabs((current) => current.filter((tab) => tab.workspaceId !== removedWorkspaceId));
      if (activeEditorDocument?.workspaceId === removedWorkspaceId) setActiveEditorKey(null);
      setGatewayStatus((current) => ({ ...current, workspaceCount: updated.length }));
      setWorkspaceToRemove(null);
    } catch (error) {
      setNotice(`Could not remove that project: ${errorMessage(error)}`);
    } finally {
      setRemovingId(null);
    }
  }

  function replaceWorkspace(updated: Workspace) {
    setWorkspaces((current) =>
      current.map((workspace) => (workspace.id === updated.id ? updated : workspace)),
    );
  }

  async function handleAccessChange(workspace: Workspace, accessMode: WorkspaceAccessMode) {
    setNotice(null);
    setUpdatingId(workspace.id);
    try {
      replaceWorkspace(await updateWorkspaceAccess(workspace.id, accessMode));
    } catch (error) {
      setNotice(`Could not change project access: ${errorMessage(error)}`);
    } finally {
      setUpdatingId(null);
    }
  }

  async function handleChangePolicyChange(
    workspace: Workspace,
    changePolicy: WorkspaceChangePolicy,
  ) {
    setNotice(null);
    setUpdatingId(workspace.id);
    try {
      replaceWorkspace(await updateWorkspaceChangePolicy(workspace.id, changePolicy));
      setNotice(
        changePolicy === "automatic"
          ? `${workspace.name}: AI edits will apply automatically with version protection.`
          : `${workspace.name}: AI edits will wait for local review.`,
      );
    } catch (error) {
      setNotice(`Could not change the AI edit policy: ${errorMessage(error)}`);
    } finally {
      setUpdatingId(null);
    }
  }

  async function handlePendingChange(
    change: ChangeRecord,
    action: "approve" | "reject",
  ) {
    setNotice(null);
    setChangeBusyId(change.id);
    try {
      if (action === "approve") {
        await approveChange(change.id);
        setNotice(`Applied ${change.primaryPath} and saved it to version history.`);
      } else {
        await rejectChange(change.id);
        setNotice(`Rejected ${change.primaryPath}.`);
      }
      await refreshChanges();
    } catch (error) {
      const verb = action === "approve" ? "apply" : "reject";
      setNotice(`Could not ${verb} that AI change: ${errorMessage(error)}`);
      await refreshChanges().catch(() => undefined);
    } finally {
      setChangeBusyId(null);
    }
  }

  async function handleCommandPolicyChange(workspace: Workspace, commandPolicy: CommandPolicy) {
    setNotice(null);
    setUpdatingId(workspace.id);
    try {
      replaceWorkspace(await updateWorkspaceCommandPolicy(workspace.id, commandPolicy));
    } catch (error) {
      setNotice(`Could not change the command policy: ${errorMessage(error)}`);
    } finally {
      setUpdatingId(null);
    }
  }

  async function handlePublicTunnelConfigure(provider: PublicTunnelProvider, credential: string, publicUrl?: string) {
    setNotice(null);
    setPublicTunnelBusy(true);
    try {
      setPublicTunnelStatus(await configurePublicTunnel(provider, credential, publicUrl));
      setGatewayStatus(await getGatewayStatus());
      setNotice(provider === "direct"
        ? "Direct HTTPS is prepared locally. The public route becomes usable after a routable IPv4/IPv6, router forwarding, and trusted TLS are in place."
        : `${provider === "cloudflare" ? "Cloudflare" : "ngrok"} public connection is ready. Copy the MCP URL and connect it in ChatGPT once.`);
    } catch (error) {
      setNotice(`Public connection failed: ${errorMessage(error)}`);
      setPublicTunnelStatus(await getPublicTunnelStatus().catch(() => initialPublicTunnelStatus));
      throw error;
    } finally {
      setPublicTunnelBusy(false);
    }
  }

  async function handleDirectCertificateProvision() {
    setNotice(null);
    setPublicTunnelBusy(true);
    try {
      setPublicTunnelStatus(await provisionDirectHttpsCertificate(false));
      setGatewayStatus(await getGatewayStatus());
      setNotice("Trusted Let’s Encrypt certificate loaded for Direct HTTPS.");
    } catch (error) {
      setNotice(`Could not provision the Direct HTTPS certificate: ${errorMessage(error)}`);
      setPublicTunnelStatus(await getPublicTunnelStatus().catch(() => initialPublicTunnelStatus));
    } finally {
      setPublicTunnelBusy(false);
    }
  }

  async function handlePublicTunnelRestart() {
    setNotice(null);
    setPublicTunnelBusy(true);
    try {
      setPublicTunnelStatus(await restartPublicTunnel());
      setGatewayStatus(await getGatewayStatus());
      setNotice("Public MCP connection restarted.");
    } catch (error) {
      setNotice(`Could not restart public connection: ${errorMessage(error)}`);
      setPublicTunnelStatus(await getPublicTunnelStatus().catch(() => initialPublicTunnelStatus));
    } finally {
      setPublicTunnelBusy(false);
    }
  }

  async function handlePublicTunnelForget() {
    setConfirmForgetPublicTunnel(true);
  }

  async function handleRevokeMcpAccess() {
    setConfirmRevokeMcpAccess(true);
  }

  async function performRevokeMcpAccess() {
    setNotice(null);
    setPublicTunnelBusy(true);
    try {
      await revokeMcpAccess();
      setNotice("MCP access revoked. ChatGPT will need to sign in with RepoTunnel again.");
    } catch (error) {
      setNotice(`Could not revoke MCP access: ${errorMessage(error)}`);
    } finally {
      setPublicTunnelBusy(false);
      setConfirmRevokeMcpAccess(false);
    }
  }

  async function performPublicTunnelForget() {
    setNotice(null);
    setPublicTunnelBusy(true);
    try {
      setPublicTunnelStatus(await clearPublicTunnel());
      setNotice("Public connection setup removed from this device.");
    } catch (error) {
      setNotice(`Could not remove public connection setup: ${errorMessage(error)}`);
    } finally {
      setPublicTunnelBusy(false);
      setConfirmForgetPublicTunnel(false);
    }
  }

  async function handleChatConnect(tunnelId: string, apiKey: string) {
    setNotice(null);
    setConnectionBusy(true);
    try {
      const status = await startChatConnection(tunnelId, apiKey);
      setConnectionStatus(status);
      setGatewayStatus(await getGatewayStatus());
    } catch (error) {
      setNotice(`ChatGPT connection failed: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  async function handleChatClientInstall() {
    setNotice(null);
    setConnectionBusy(true);
    try {
      const message = await installOfficialTunnelClient();
      setConnectionStatus(await getChatConnectionStatus());
      setNotice(message);
    } catch (error) {
      setNotice(`Could not install the official OpenAI tunnel-client: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  async function handleChatPause() {
    setNotice(null);
    setConnectionBusy(true);
    try {
      setConnectionStatus(await pauseChatConnection());
    } catch (error) {
      setNotice(`Could not pause OpenAI Secure Tunnel: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  async function handleChatResume() {
    setNotice(null);
    setConnectionBusy(true);
    try {
      setConnectionStatus(await resumeChatConnection());
    } catch (error) {
      setNotice(`Could not resume OpenAI Secure Tunnel: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  async function handleChatRemember() {
    setNotice(null);
    setConnectionBusy(true);
    try {
      setConnectionStatus(await rememberChatConnection());
      setNotice("OpenAI Secure Tunnel saved in the system keyring. It will reopen paused, ready for Resume.");
    } catch (error) {
      setNotice(`Could not save OpenAI tunnel in the system keyring: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  async function handleChatDisconnect() {
    setNotice(null);
    setConnectionBusy(true);
    try {
      setConnectionStatus(await stopChatConnection());
    } catch (error) {
      setNotice(`Could not stop the ChatGPT connection: ${errorMessage(error)}`);
    } finally {
      setConnectionBusy(false);
    }
  }

  function selectedWorkspace(): Workspace | null {
    if (!selectedWorkspaceId) return null;
    return workspaces.find((workspace) => workspace.id === selectedWorkspaceId) ?? null;
  }

  async function handleCreateCheckpoint() {
    const workspace = selectedWorkspace();
    if (!workspace) {
      setNotice("Open a project before creating a checkpoint.");
      return;
    }

    setNotice(null);
    setCheckpointBusy(true);
    try {
      const result = await createCheckpoint(workspace.id);
      setSafetyScanResult(null);
      setCheckpointResult(result);
    } catch (error) {
      setNotice(`Could not create checkpoint: ${errorMessage(error)}`);
    } finally {
      setCheckpointBusy(false);
    }
  }

  async function handleSafetyScan() {
    const workspace = selectedWorkspace();
    if (!workspace) {
      setNotice("Open a project before running a safety scan.");
      return;
    }

    setNotice(null);
    setSafetyBusy(true);
    try {
      const result = await runSafetyScan(workspace.id);
      setCheckpointResult(null);
      setSafetyScanResult(result);
    } catch (error) {
      setNotice(`Safety scan failed: ${errorMessage(error)}`);
    } finally {
      setSafetyBusy(false);
    }
  }

  async function handleAiAccessToggle() {
    setNotice(null);
    setAiAccessBusy(true);
    try {
      const result = await setAiAccessPaused(!aiAccessPaused);
      setAiAccessPausedState(result.paused);
      setNotice(result.paused
        ? "AI access paused. MCP clients cannot read or change approved project files until you resume access."
        : "AI access resumed. Connected MCP clients can use approved projects again.");
    } catch (error) {
      setNotice(`Could not update AI access: ${errorMessage(error)}`);
    } finally {
      setAiAccessBusy(false);
    }
  }

  async function handleRestoreVersion(versionId: string | null) {
    const workspace = selectedWorkspace();
    if (!workspace) {
      setNotice("Select a project before restoring version history.");
      return;
    }

    setNotice(null);
    setVersionBusy(true);
    try {
      const result = await restoreVersion(workspace.id, versionId);
      // A successful restore must not depend on the unrelated activity reader.
      await refreshProjectVersions();
      await refreshChanges().catch(() => undefined);
      setNotice(`Version restored. ${result.restoredFiles} files restored${result.removedFiles ? `, ${result.removedFiles} newer files removed` : ""}. Later versions remain saved.`);
    } catch (error) {
      setNotice(`Could not restore version: ${errorMessage(error)}`);
      throw error;
    } finally {
      setVersionBusy(false);
    }
  }

  async function handleClearVersionHistory() {
    const workspace = selectedWorkspace();
    if (!workspace) {
      setNotice("Select a project before clearing version history.");
      return;
    }

    setNotice(null);
    try {
      const result = await clearVersionHistory(workspace.id);
      await refreshChanges();
      const removedRecords = result.removedChanges + result.removedActivities + result.removedOperationalRecords;
      setNotice(
        `History cleared. Removed ${result.removedVersions} saved ${result.removedVersions === 1 ? "version" : "versions"} and ${removedRecords} activity ${removedRecords === 1 ? "record" : "records"}. Current project files were not changed.`,
      );
    } catch (error) {
      setNotice(`Could not clear history: ${errorMessage(error)}`);
      throw error;
    }
  }

  async function handleOpenEditorFile(workspace: Workspace, entry: DirectoryEntry) {
    if (entry.kind !== "file") return;
    const key = editorKey(workspace.id, entry.path);
    const existing = editorTabsRef.current.find((tab) => tab.key === key);
    setSelectedWorkspaceId(workspace.id);
    rememberRecentEditorFile(workspace.id, entry.path);
    setActiveView("editor");
    if (existing) {
      setActiveEditorKey(key);
      return;
    }

    try {
      const document = await loadEditorDocument(workspace, entry);
      setEditorTabs((current) => current.some((tab) => tab.key === key) ? current : [...current, document]);
      setActiveEditorKey(key);
    } catch (error) {
      setNotice(`Could not open ${entry.path}: ${errorMessage(error)}`);
    }
  }

  async function handleOpenEditorPath(workspaceId: string, path: string, line = 1, column = 1) {
    const workspace = workspaces.find((item) => item.id === workspaceId);
    if (!workspace) {
      setNotice("That file belongs to a project that is no longer approved.");
      return;
    }
    try {
      const info = await getFileInfo(workspaceId, path);
      if (info.kind !== "file") throw new Error("The selected path is not a regular file.");
      const entry: DirectoryEntry = {
        name: path.split("/").pop() ?? path,
        path,
        kind: "file",
        size: info.size,
        modifiedAt: info.modifiedAt,
      };
      await handleOpenEditorFile(workspace, entry);
      const key = editorKey(workspaceId, path);
      setActiveEditorKey(key);
      if (line > 1 || column > 1) setEditorRevealLocation({ key, line, column, token: Date.now() });
    } catch (error) {
      setNotice(`Could not open ${path}: ${errorMessage(error)}`);
    }
  }

  async function handleOpenEditorProblem(workspaceId: string, path: string, line: number, column: number) {
    const workspace = workspaces.find((item) => item.id === workspaceId);
    if (!workspace) {
      setNotice("That problem belongs to a project that is no longer approved.");
      return;
    }
    try {
      const info = await getFileInfo(workspaceId, path);
      if (info.kind !== "file") throw new Error("The diagnostic path is not a regular file.");
      const entry: DirectoryEntry = {
        name: path.split("/").pop() ?? path,
        path,
        kind: "file",
        size: info.size,
        modifiedAt: info.modifiedAt,
      };
      await handleOpenEditorFile(workspace, entry);
      const key = editorKey(workspaceId, path);
      setActiveEditorKey(key);
      setEditorRevealLocation({ key, line, column, token: Date.now() });
    } catch (error) {
      setNotice(`Could not open diagnostic ${path}: ${errorMessage(error)}`);
    }
  }

  function handleEditorSelect(key: string) {
    setActiveEditorKey(key);
    const tab = editorTabsRef.current.find((item) => item.key === key);
    if (tab) setSelectedWorkspaceId(tab.workspaceId);
  }

  function handleEditorChange(key: string, content: string) {
    const next = editorTabsRef.current.map((tab) => tab.key === key && !tab.readonly
      ? { ...tab, content, dirty: content !== tab.savedContent, updatedExternally: false }
      : tab);
    // Keep the authoritative draft synchronous for save/external-change safety,
    // but render the surrounding app as a transition so keystrokes stay native-fast.
    editorTabsRef.current = next;
    startTransition(() => setEditorTabs(next));
  }

  async function handleEditorSave(key: string): Promise<boolean> {
    const tab = editorTabsRef.current.find((item) => item.key === key);
    if (!tab || tab.kind !== "text" || tab.readonly || tab.externalDeleted) return false;
    setEditorSavingKey(key);
    try {
      const result = await saveEditorFile(tab.workspaceId, tab.path, tab.content, tab.savedContent);
      if (!result.applied) throw new Error("RepoTunnel did not apply the manual save.");
      const file = await readFile(tab.workspaceId, tab.path);
      setEditorTabs((current) => current.map((item) => item.key === key ? {
        ...item,
        content: file.content,
        savedContent: file.content,
        size: file.size,
        modifiedAt: file.modifiedAt,
        dirty: false,
        conflict: false,
        externalContent: null,
        externalModifiedAt: null,
        externalDeleted: false,
        updatedExternally: false,
      } : item));
      setProjectTreeRefreshToken((current) => current + 1);
      await refreshChanges().catch(() => undefined);
      await refreshGitStatus().catch(() => undefined);
      setNotice(`Saved ${tab.path}. A restore point was added to History.`);
      return true;
    } catch (error) {
      const message = errorMessage(error);
      if (/changed externally/i.test(message)) {
        editorSavingKeyRef.current = null;
        await syncEditorFiles().catch(() => undefined);
      }
      setNotice(`Could not save ${tab.path}: ${message}`);
      return false;
    } finally {
      setEditorSavingKey(null);
    }
  }

  function handleEditorClose(key: string) {
    const tab = editorTabsRef.current.find((item) => item.key === key);
    if (!tab) return;
    setClosedEditorTabs((current) => [
      { workspaceId: tab.workspaceId, path: tab.path },
      ...current.filter((item) => !(item.workspaceId === tab.workspaceId && item.path === tab.path)),
    ].slice(0, 20));
    setEditorTabs((current) => current.filter((item) => item.key !== key));
    if (secondaryEditorKey === key) setSecondaryEditorKey(null);
    if (activeEditorKey === key) {
      const remaining = editorTabsRef.current.filter((item) => item.key !== key);
      setActiveEditorKey(remaining.at(-1)?.key ?? null);
    }
  }

  async function handleReopenClosedEditor() {
    const target = closedEditorTabs[0];
    if (!target) return;
    const workspace = workspaces.find((item) => item.id === target.workspaceId);
    if (!workspace) {
      setClosedEditorTabs((current) => current.slice(1));
      setNotice("That recently closed file belongs to a project that is no longer approved.");
      return;
    }
    try {
      const info = await getFileInfo(target.workspaceId, target.path);
      if (info.kind !== "file") throw new Error("The recently closed path is no longer a file.");
      const entry: DirectoryEntry = {
        name: target.path.split("/").pop() ?? target.path,
        path: target.path,
        kind: "file",
        size: info.size,
        modifiedAt: info.modifiedAt,
      };
      setClosedEditorTabs((current) => current.slice(1));
      await handleOpenEditorFile(workspace, entry);
    } catch (error) {
      setClosedEditorTabs((current) => current.slice(1));
      setNotice(`Could not reopen ${target.path}: ${errorMessage(error)}`);
    }
  }

  function handleSelectWorkspaceSafe(workspaceId: string) {
    if (workspaceId === selectedWorkspaceId) {
      if (activeView === "overview") setSelectedWorkspaceId(null);
      return;
    }
    const dirty = editorTabsRef.current.filter((tab) => tab.workspaceId === selectedWorkspaceId && tab.dirty);
    if (dirty.length > 0) {
      setPendingWorkspaceSelection(workspaceId);
      return;
    }
    setSelectedWorkspaceId(workspaceId);
  }

  async function handleEditorOpenExternal(key: string) {
    const tab = editorTabsRef.current.find((item) => item.key === key);
    if (!tab) return;
    try {
      await openWorkspacePathLocal(tab.workspaceId, tab.path);
      setNotice(`Opened ${tab.path} with the system application.`);
    } catch (error) {
      setNotice(`Could not open ${tab.path}: ${errorMessage(error)}`);
    }
  }

  function handleReloadExternal(key: string) {
    setEditorTabs((current) => current.map((tab) => tab.key === key && tab.externalContent !== null ? {
      ...tab,
      content: tab.externalContent,
      savedContent: tab.externalContent,
      modifiedAt: tab.externalModifiedAt,
      dirty: false,
      conflict: false,
      externalContent: null,
      externalModifiedAt: null,
      updatedExternally: true,
    } : tab));
  }

  function handleKeepLocal(key: string) {
    setEditorTabs((current) => current.map((tab) => tab.key === key ? {
      ...tab,
      savedContent: tab.externalContent ?? tab.savedContent,
      modifiedAt: tab.externalModifiedAt ?? tab.modifiedAt,
      dirty: tab.content !== (tab.externalContent ?? tab.savedContent),
      conflict: false,
      externalContent: null,
      externalModifiedAt: null,
    } : tab));
  }

  function handleEntryRemoved(workspaceId: string, path: string, kind: DirectoryEntry["kind"]) {
    const prefix = `${path}/`;
    const removed = (tab: EditorDocument) => tab.workspaceId === workspaceId
      && (tab.path === path || (kind === "directory" && tab.path.startsWith(prefix)));
    const previousTabs = editorTabsRef.current;
    const nextTabs = previousTabs.filter((tab) => !removed(tab));
    setEditorTabs(nextTabs);
    const active = previousTabs.find((tab) => tab.key === activeEditorKey);
    if (active && removed(active)) setActiveEditorKey(nextTabs.at(-1)?.key ?? null);
    const secondary = previousTabs.find((tab) => tab.key === secondaryEditorKey);
    if (secondary && removed(secondary)) setSecondaryEditorKey(null);
    setProjectTreeRefreshToken((current) => current + 1);
    refreshChanges().catch(() => undefined);
    refreshGitStatus().catch(() => undefined);
  }

  function handleEntryRenamed(workspaceId: string, oldPath: string, newPath: string, kind: DirectoryEntry["kind"]) {
    const prefix = `${oldPath}/`;
    const nextTabs = editorTabsRef.current.map((tab) => {
      if (tab.workspaceId !== workspaceId) return tab;
      if (tab.path !== oldPath && !(kind === "directory" && tab.path.startsWith(prefix))) return tab;
      const nextPath = tab.path === oldPath ? newPath : `${newPath}/${tab.path.slice(prefix.length)}`;
      return { ...tab, key: editorKey(workspaceId, nextPath), path: nextPath, name: nextPath.split("/").pop() ?? nextPath, language: editorLanguage(nextPath) };
    });
    const previousActive = editorTabsRef.current.find((tab) => tab.key === activeEditorKey);
    const nextActive = previousActive ? nextTabs.find((tab) => tab.workspaceId === previousActive.workspaceId && (
      previousActive.path === oldPath ? tab.path === newPath :
      kind === "directory" && previousActive.path.startsWith(prefix) ? tab.path === `${newPath}/${previousActive.path.slice(prefix.length)}` :
      tab.path === previousActive.path
    )) : null;
    const previousSecondary = editorTabsRef.current.find((tab) => tab.key === secondaryEditorKey);
    const nextSecondary = previousSecondary ? nextTabs.find((tab) => tab.workspaceId === previousSecondary.workspaceId && (
      previousSecondary.path === oldPath ? tab.path === newPath :
      kind === "directory" && previousSecondary.path.startsWith(prefix) ? tab.path === `${newPath}/${previousSecondary.path.slice(prefix.length)}` :
      tab.path === previousSecondary.path
    )) : null;
    setEditorTabs(nextTabs);
    if (nextActive) setActiveEditorKey(nextActive.key);
    if (nextSecondary) setSecondaryEditorKey(nextSecondary.key);
    setProjectTreeRefreshToken((current) => current + 1);
    refreshChanges().catch(() => undefined);
    refreshGitStatus().catch(() => undefined);
  }

  function handleGatewayToggle() {
    if (gatewayStatus.running) {
      setConfirmStopGateway(true);
      return;
    }
    void performGatewayToggle(false);
  }

  async function performGatewayToggle(stop: boolean) {
    setNotice(null);
    setGatewayBusy(true);
    try {
      const status = stop ? await stopGateway() : await startGateway();
      setGatewayStatus(status);
      setPublicTunnelStatus(await getPublicTunnelStatus());
      setConnectionStatus(await getChatConnectionStatus());
      setNotice(stop ? "Gateway stopped cleanly." : "Gateway started.");
    } catch (error) {
      setNotice(`Gateway action failed: ${errorMessage(error)}`);
    } finally {
      setGatewayBusy(false);
      setConfirmStopGateway(false);
    }
  }

  function renderPage() {
    if (activeView === "projects") {
      return (
        <div className="page-stack projects-page-stack">
          <WorkspaceList
            workspaces={workspaces}
            adding={adding}
            removingId={removingId}
            updatingId={updatingId}
            workspaceHealth={workspaceHealth}
            relocatingWorkspaceId={relocatingWorkspaceId}
            onAdd={handleAddWorkspace}
            onRemove={setWorkspaceToRemove}
            onAccessChange={handleAccessChange}
            onChangePolicyChange={handleChangePolicyChange}
            onCommandPolicyChange={handleCommandPolicyChange}
            onRelocate={(workspace) => void handleRelocateWorkspace(workspace)}
            onRetryHealth={(workspaceId) => void handleWorkspaceHealthRetry(workspaceId)}
          />
          <ProjectSetupPanel workspaces={workspaces} selectedWorkspaceId={selectedWorkspaceId} onNotice={setNotice} />
          <ProjectMemoryPanel workspaces={workspaces} selectedWorkspaceId={selectedWorkspaceId} onNotice={setNotice} />
          <ProjectOverviewPanel workspaces={workspaces} />
        </div>
      );
    }

    if (activeView === "agents") {
      return (
        <AgentsPanel
          workspaces={workspaces}
          selectedWorkspaceId={agentsWorkspaceId}
          onSelectWorkspace={setAgentsWorkspaceId}
          onNotice={setNotice}
        />
      );
    }

    if (activeView === "team") {
      return (
        <TeamPanel
          workspaces={workspaces}
          selectedWorkspaceId={teamWorkspaceId}
          onSelectWorkspace={setTeamWorkspaceId}
          onNotice={setNotice}
        />
      );
    }


    if (activeView === "models") {
      return (
        <ModelHub
          snapshot={modelHub}
          loading={modelHubLoading}
          onSnapshotChange={setModelHub}
          onNotice={setNotice}
        />
      );
    }

    if (activeView === "changes") {
      return (
        <div className="page-stack">
          <PendingChangeReview
            changes={changes}
            busyId={changeBusyId}
            onApprove={(change) => void handlePendingChange(change, "approve")}
            onReject={(change) => void handlePendingChange(change, "reject")}
          />
          <ChangeHistoryPanel
            timeline={versionTimeline}
            activityTimeline={activityTimeline}
            workspaceName={selectedWorkspace()?.name ?? null}
            busy={versionBusy}
            onRestore={handleRestoreVersion}
            onClear={handleClearVersionHistory}
            onRefresh={() => {
              void refreshProjectHistory()
                .catch((error) => setNotice(`Could not refresh history: ${errorMessage(error)}`));
            }}
          />
          <CheckpointManager
            workspaces={workspaces}
            selectedWorkspaceId={selectedWorkspaceId}
            onError={(message) => setNotice(`Checkpoint: ${message}`)}
            onNotice={setNotice}
            onRestored={() => {
              refreshChanges().catch(() => undefined);
            }}
          />
        </div>
      );
    }

    if (activeView === "checks") {
      return (
        <WorkflowPanel
          workspaces={workspaces}
          gatewayRunning={gatewayStatus.running}
          chatConnected={publicTunnelStatus.ready || connectionStatus.ready}
        />
      );
    }

    if (activeView === "commands") {
      return (
        <ExecutionPanel
          workspaces={workspaces}
          gatewayRunning={gatewayStatus.running}
          onError={handleExecutionError}
          onNotice={setNotice}
        />
      );
    }

    if (activeView === "phone") return <PhonePanel />;
    if (activeView === "remoteMachines") return <RemoteMachinesPanel />;

    if (activeView === "httpsSetup") {
      return (
        <div className="page-stack guide-page-stack">
          <SecureMcpTunnelGuide />
          <section className="guide-direct-https-section" aria-labelledby="guide-direct-https-heading">
            <header className="guide-direct-https-heading">
              <span className="section-kicker">OPTIONAL ALTERNATIVE</span>
              <h2 id="guide-direct-https-heading">Direct HTTPS setup</h2>
              <p>
                Prefer a public HTTPS endpoint instead? Keep using the existing Direct HTTPS guide below.
                This setup is optional and independent of OpenAI Secure MCP Tunnel.
              </p>
            </header>
            <HttpsSetupGuide
              onError={(message) => setNotice(`HTTPS Setup: ${message}`)}
            />
          </section>
        </div>
      );
    }

    if (activeView === "video") {
      return (
        <VideoPanel
          workspaces={workspaces}
          selectedWorkspaceId={selectedWorkspaceId}
          onNotice={setNotice}
        />
      );
    }

    if (activeView === "git") {
      return (
        <GitPanel
          workspaces={workspaces}
          gatewayRunning={gatewayStatus.running}
          onError={(message) => setNotice(`Git: ${message}`)}
          onChangeQueued={() => refreshChanges().catch(() => undefined)}
        />
      );
    }

    if (activeView === "connections") {
      return (
        <div className="page-stack">
          <GatewayPanel
            status={gatewayStatus}
            connection={connectionStatus}
            publicTunnel={publicTunnelStatus}
            aiAccessPaused={aiAccessPaused}
            busy={gatewayBusy}
            onToggle={handleGatewayToggle}
          />
          <PublicTunnelPanel
            status={publicTunnelStatus}
            gatewayRunning={gatewayStatus.running}
            busy={publicTunnelBusy}
            onConfigure={handlePublicTunnelConfigure}
            onRestart={handlePublicTunnelRestart}
            onProvisionCertificate={handleDirectCertificateProvision}
            onRevoke={handleRevokeMcpAccess}
            onForget={handlePublicTunnelForget}
          />
          <ChatConnectionPanel
            status={connectionStatus}
            gatewayRunning={gatewayStatus.running}
            busy={connectionBusy}
            aiAccessPaused={aiAccessPaused}
            onConnect={handleChatConnect}
            onDisconnect={handleChatDisconnect}
            onPause={handleChatPause}
            onResume={handleChatResume}
            onRemember={handleChatRemember}
            onInstallClient={handleChatClientInstall}
            onOpenGuide={() => setActiveView("httpsSetup")}
          />
        </div>
      );
    }

    if (activeView === "help") return <HelpPanel />;
    return (
      <ProductionPanel
        onError={(message) => setNotice(`Runtime: ${message}`)}
        onNotice={setNotice}
        hasUnsavedChanges={editorSavingKey !== null || editorTabs.some((tab) => tab.dirty)}
      />
    );
  }

  return (
    <div className="desktop-app">
      <WindowChrome />
      <div className={`desktop-shell ${focusMode ? "focus-mode" : ""} ${activeView === "video" ? "video-view" : ""} ${activeView === "phone" ? "phone-view" : ""} ${activeView === "httpsSetup" ? "https-setup-view" : ""} ${activeView === "remoteMachines" ? "remote-computers-view" : ""}`}>
        <AppSidebar
          activeView={activeView}
          pendingCount={pendingCount}
          onNavigate={setActiveView}
        />

        {activeView !== "video" && activeView !== "phone" && activeView !== "httpsSetup" && activeView !== "remoteMachines" ? (
          <ProjectRail
            workspaces={workspaces}
            selectedWorkspaceId={selectedWorkspaceId}
            activeEditorPath={activeEditorDocument?.workspaceId === selectedWorkspaceId ? activeEditorDocument.path : null}
            refreshToken={projectTreeRefreshToken}
            gitChanges={gitStatus?.available ? gitStatus.changes : []}
            workspaceHealth={workspaceHealth}
            relocatingWorkspaceId={relocatingWorkspaceId}
            onSelectWorkspace={handleSelectWorkspaceSafe}
            onRemoveWorkspace={setWorkspaceToRemove}
            onOpenFile={(workspace, entry) => void handleOpenEditorFile(workspace, entry)}
            onEntryRemoved={handleEntryRemoved}
            onEntryRenamed={handleEntryRenamed}
            onRelocateWorkspace={(workspace) => void handleRelocateWorkspace(workspace)}
            onRetryWorkspace={(workspaceId) => void handleWorkspaceHealthRetry(workspaceId)}
            onNotice={setNotice}
          />
        ) : null}

        <main className={`main-view ${activeView === "overview" ? "home-main-view" : ""} ${activeView === "editor" ? "editor-main-view" : ""} ${activeView === "video" ? "video-main-view" : ""} ${activeView === "phone" ? "phone-main-view" : ""} ${activeView === "httpsSetup" ? "https-setup-main-view" : ""} ${activeView === "remoteMachines" ? "remote-computers-main-view" : ""}`}>
          <AppHeader
            view={activeView}
            gatewayRunning={gatewayStatus.running}
            connectionReady={publicTunnelStatus.ready || connectionStatus.ready}
            aiAccessPaused={aiAccessPaused}
            focusMode={focusMode}
            onToggleFocusMode={() => setFocusMode((current) => !current)}
          />

          {notice ? (
            <div className="notice desktop-notice" role="alert">
              <span>{notice}</span>
              <button type="button" onClick={() => setNotice(null)} aria-label="Dismiss message">×</button>
            </div>
          ) : null}

          <AppErrorBoundary
            resetKey={`${activeView}:${selectedWorkspaceId ?? "none"}`}
            onGoHome={() => setActiveView("overview")}
          >
          <Suspense fallback={<section className="loading-state" aria-live="polite"><div className="loader" aria-hidden="true" /><span>Opening section…</span></section>}>
          {loading ? (
            <section className="loading-state" aria-live="polite">
              <div className="loader" aria-hidden="true" />
              <span>Loading RepoTunnel…</span>
            </section>
          ) : activeView === "overview" ? (
            <HomeWorkspace
              gateway={gatewayStatus}
              connection={connectionStatus}
              publicTunnel={publicTunnelStatus}
              workspaces={workspaces}
              selectedWorkspace={selectedWorkspace()}
              modelHub={modelHub}
              currentFile={homeCurrentFile}
              selection={homeSelection}
              errors={homeErrors}
              gatewayBusy={gatewayBusy}
              adding={adding}
              checkpointBusy={checkpointBusy}
              safetyBusy={safetyBusy}
              aiAccessBusy={aiAccessBusy}
              aiAccessPaused={aiAccessPaused}
              onModelHubChange={setModelHub}
              onToggleGateway={handleGatewayToggle}
              onAddProject={handleAddWorkspace}
              onCreateProject={() => setShowNewProject(true)}
              onCreateCheckpoint={handleCreateCheckpoint}
              onSafetyScan={handleSafetyScan}
              onToggleAiAccess={handleAiAccessToggle}
              onNavigate={setActiveView}
            />
          ) : activeView === "editor" ? (
            <WorkspaceEditor
              tabs={editorTabs}
              activeKey={activeEditorKey}
              savingKey={editorSavingKey}
              workspacePathById={workspacePathById}
              gitChanges={gitStatus?.available ? gitStatus.changes : []}
              revealLocation={editorRevealLocation}
              secondaryKey={secondaryEditorKey}
              onSecondaryChange={setSecondaryEditorKey}
              onSelect={handleEditorSelect}
              onClose={handleEditorClose}
              onChange={handleEditorChange}
              onSave={handleEditorSave}
              onOpenExternal={(key) => void handleEditorOpenExternal(key)}
              onReloadExternal={handleReloadExternal}
              onKeepLocal={handleKeepLocal}
              onDismissExternalNotice={(key) => setEditorTabs((current) => current.map((tab) => tab.key === key ? { ...tab, updatedExternally: false } : tab))}
              onOpenProblem={(workspaceId, path, line, column) => void handleOpenEditorProblem(workspaceId, path, line, column)}
              onSelectionContext={setEditorSelectionContext}
              onProblemsChange={setEditorProblems}
              canReopenClosed={closedEditorTabs.length > 0}
              onReopenClosed={() => void handleReopenClosedEditor()}
              onNotice={setNotice}
            />
          ) : (
            <div className="page-scroll">
              <div className="page-content">{renderPage()}</div>
            </div>
          )}
          </Suspense>
          </AppErrorBoundary>
        </main>
      </div>

      <WorkspaceProductivity
        workspaces={workspaces}
        selectedWorkspaceId={selectedWorkspaceId}
        activeFile={activeView === "editor" && activeEditorDocument ? { workspaceId: activeEditorDocument.workspaceId, path: activeEditorDocument.path, dirty: activeEditorDocument.dirty } : null}
        onOpenPath={(workspaceId, path, line, column) => void handleOpenEditorPath(workspaceId, path, line, column)}
        onSaveActive={() => { if (activeEditorKey) void handleEditorSave(activeEditorKey); }}
        onOpenExternalActive={() => { if (activeEditorKey) void handleEditorOpenExternal(activeEditorKey); }}
        onRefreshProject={() => { setProjectTreeRefreshToken((current) => current + 1); void refreshGitStatus(); }}
        onNavigate={setActiveView}
        onNotice={setNotice}
        focusMode={focusMode}
        onToggleFocusMode={() => setFocusMode((current) => !current)}
      />

      {workspaceToRemove ? (
        <ConfirmationDialog
          title="Remove project?"
          message={`RepoTunnel will forget “${workspaceToRemove.name}”. Nothing inside the project folder will be deleted.`}
          confirmLabel="Remove project"
          busy={removingId === workspaceToRemove.id}
          onCancel={() => setWorkspaceToRemove(null)}
          onConfirm={confirmWorkspaceRemoval}
        />
      ) : null}

      {pendingWorkspaceSelection ? (
        <ConfirmationDialog
          title="Switch projects with unsaved edits?"
          message="One or more files in the current project have unsaved edits. RepoTunnel will keep those drafts session-protected and leave their tabs open while you switch projects."
          confirmLabel="Switch project"
          variant="primary"
          onCancel={() => setPendingWorkspaceSelection(null)}
          onConfirm={() => {
            setSelectedWorkspaceId(pendingWorkspaceSelection);
            setPendingWorkspaceSelection(null);
          }}
        />
      ) : null}

      {showNewProject ? (
        <NewProjectDialog
          busy={creatingProject}
          onCancel={() => setShowNewProject(false)}
          onCreate={handleCreateProject}
        />
      ) : null}

      {confirmStopGateway ? (
        <ConfirmationDialog
          title="Stop the MCP gateway?"
          message="This cleanly stops the local MCP gateway and managed remote connections. Your projects, Team sessions, History, and saved public setup remain unchanged."
          confirmLabel="Stop gateway"
          busy={gatewayBusy}
          busyLabel="Stopping…"
          onCancel={() => setConfirmStopGateway(false)}
          onConfirm={() => void performGatewayToggle(true)}
        />
      ) : null}

      {confirmRevokeMcpAccess ? (
        <ConfirmationDialog
          title="Revoke MCP access?"
          message="This immediately invalidates the current MCP access and refresh credentials. Your public endpoint, tunnel-provider setup, projects, and history remain unchanged. ChatGPT will need to sign in with RepoTunnel again when it next connects."
          confirmLabel="Revoke access"
          busy={publicTunnelBusy}
          busyLabel="Revoking…"
          onCancel={() => setConfirmRevokeMcpAccess(false)}
          onConfirm={() => void performRevokeMcpAccess()}
        />
      ) : null}

      {confirmForgetPublicTunnel ? (
        <ConfirmationDialog
          title="Forget public connection setup?"
          message="This removes the saved public-tunnel credential and endpoint configuration from this device. Your project files and RepoTunnel history are not affected."
          confirmLabel="Forget setup"
          busy={publicTunnelBusy}
          busyLabel="Removing…"
          onCancel={() => setConfirmForgetPublicTunnel(false)}
          onConfirm={() => void performPublicTunnelForget()}
        />
      ) : null}

      <HomeFeatureDialog
        checkpoint={checkpointResult}
        safetyScan={safetyScanResult}
        onClose={() => {
          setCheckpointResult(null);
          setSafetyScanResult(null);
        }}
      />
    </div>
  );
}

export default App;
