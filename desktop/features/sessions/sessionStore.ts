import { invoke } from "@tauri-apps/api/core";
import { create } from "zustand";

export interface SessionGroup {
  id: string;
  name?: string | null;
  session_ids: string[];
  created_at: string;
}

export interface AgentSession {
  id: string;
  project_id: string;
  source_directory: string;
  directory: string;
  provider: string;
  model: string;
  title?: string | null;
  group_id?: string;
  parent_session_id?: string | null;
  created_at: string;
  last_edited_at?: string | null;
}

export interface ProviderConfig {
  name: string;
  model: string;
  api_key?: string | null;
  base_url?: string | null;
  protocol: "openai" | "anthropic";
  enabled: boolean;
}

export interface ProviderAuthState {
  provider_name: string;
  field_type: "API_KEY" | "OAUTH";
  access_token?: string | null;
  refresh_token?: string | null;
  account_id?: string | null;
  api_key?: string | null;
}

export interface ProviderOAuthProfile {
  id: string;
  provider_name: string;
  label: string;
  account_id?: string | null;
  created_at: string;
  last_used_at?: string | null;
  is_active: boolean;
}

export interface ProviderOAuthAuthorization {
  provider_name: string;
  authorization_url: string;
  redirect_uri: string;
  expires_in_seconds: number;
}

interface SessionInitPayload {
  sessions: AgentSession[];
  groups: SessionGroup[];
}

interface SessionState {
  sessions: Map<string, AgentSession>;
  groups: Map<string, SessionGroup>;
  activeSessionId: string | null;
  initialize: () => Promise<void>;
  createSession: (projectId: string, directory: string) => Promise<string>;
  createSessionChat: (sessionId: string) => Promise<{ rootSessionId: string; chatSessionId: string }>;
  setActiveSession: (id: string) => void;
  updateSessionProvider: (id: string, provider: string, model: string) => Promise<void>;
  updateSessionTitle: (id: string, title: string) => Promise<void>;
  deleteSession: (id: string) => Promise<void>;
  createGroup: (sessionIds: string[]) => Promise<string>;
  deleteGroup: (id: string) => Promise<void>;
  renameGroup: (id: string, name: string) => Promise<void>;
  addSessionToGroup: (sessionId: string, groupId: string) => Promise<void>;
  removeSessionFromGroup: (sessionId: string) => Promise<void>;
}

function mapById<T extends { id: string }>(items: T[]) {
  return new Map(items.map((item) => [item.id, item]));
}

export const useSessionStore = create<SessionState>((set, get) => {
  const pendingCreates = new Map<string, Promise<string>>();

  const refreshSessions = async () => {
    const sessions = await invoke<AgentSession[]>("get_all_sessions");
    set({ sessions: mapById(sessions) });
  };

  const refreshGroups = async () => {
    const groups = await invoke<SessionGroup[]>("get_all_session_groups");
    set({ groups: mapById(groups) });
  };

  const refreshAll = async () => {
    const { sessions, groups } = await invoke<SessionInitPayload>("init_sessions");
    set({ sessions: mapById(sessions), groups: mapById(groups) });
  };

  return {
    sessions: new Map(),
    groups: new Map(),
    activeSessionId: null,

    initialize: refreshAll,

    createSession: async (projectId, directory) => {
      const createKey = `${projectId}:${directory}`;
      const pending = pendingCreates.get(createKey);
      if (pending) return pending;

      const createPromise = (async () => {
      const providerConfigs = await invoke<ProviderConfig[]>("get_provider_configs");
      const activeConfig = providerConfigs.find((config) => config.enabled) ?? providerConfigs[0];
      const provider = activeConfig?.name ?? "anthropic";
      const model = activeConfig?.model ?? "claude-opus-4-8";

      const id = await invoke<string>("create_session", {
        projectId,
        directory,
        provider,
        model,
      });

      await refreshSessions();
      set({ activeSessionId: id });
      return id;
      })();

      pendingCreates.set(createKey, createPromise);
      try {
        return await createPromise;
      } finally {
        pendingCreates.delete(createKey);
      }
    },

    createSessionChat: async (sessionId) => {
      const result = await invoke<{ rootSessionId: string; chatSessionId: string }>("create_session_chat", { sessionId });
      await refreshAll();
      set({ activeSessionId: result.rootSessionId });
      return result;
    },

    setActiveSession: (id) => set({ activeSessionId: id }),

    updateSessionProvider: async (id, provider, model) => {
      await invoke("update_session_provider", {
        sessionId: id,
        provider,
        model,
      });
      await refreshSessions();
    },

    updateSessionTitle: async (id, title) => {
      await invoke("update_session_title", { sessionId: id, title });
      await refreshSessions();
    },

    deleteSession: async (id) => {
      await invoke("delete_session", { id });
      await refreshAll();
      if (get().activeSessionId === id) {
        set({ activeSessionId: null });
      }
    },

    createGroup: async (sessionIds) => {
      const id = await invoke<string>("create_session_group", { sessionIds });
      await refreshAll();
      return id;
    },

    deleteGroup: async (id) => {
      await invoke("delete_session_group", { id });
      await refreshAll();
    },

    renameGroup: async (id, name) => {
      const trimmedName = name.trim();
      await invoke("rename_session_group", {
        id,
        name: trimmedName ? trimmedName : null,
      });
      await refreshGroups();
    },

    addSessionToGroup: async (sessionId, groupId) => {
      await invoke("add_session_to_group", { sessionId, groupId });
      await refreshAll();
    },

    removeSessionFromGroup: async (sessionId) => {
      await invoke("remove_session_from_group", { sessionId });
      await refreshAll();
    },
  };
});
