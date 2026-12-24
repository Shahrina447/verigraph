/**
 * Mock data used when no backend is running.
 * Mirrors the psf/requests call graph structure.
 */
import type { GraphData } from "@/types/graph";

export const MOCK_GRAPH: GraphData = {
  nodes: [
    { id: "src/requests/sessions.py::Session",         kind: "class", name: "Session",         qualified_name: "requests.sessions.Session",         file_path: "src/requests/sessions.py",   start_line: 60,  end_line: 420, inbound_count: 12, outbound_count: 8  },
    { id: "src/requests/sessions.py::Session.request", kind: "func",  name: "request",         qualified_name: "requests.sessions.Session.request", file_path: "src/requests/sessions.py",   start_line: 102, end_line: 160, inbound_count: 6,  outbound_count: 5  },
    { id: "src/requests/sessions.py::Session.get",     kind: "func",  name: "get",             qualified_name: "requests.sessions.Session.get",     file_path: "src/requests/sessions.py",   start_line: 162, end_line: 170, inbound_count: 4,  outbound_count: 1  },
    { id: "src/requests/adapters.py::HTTPAdapter",     kind: "class", name: "HTTPAdapter",     qualified_name: "requests.adapters.HTTPAdapter",     file_path: "src/requests/adapters.py",   start_line: 1,   end_line: 500, inbound_count: 3,  outbound_count: 10 },
    { id: "src/requests/adapters.py::HTTPAdapter.send",kind: "func",  name: "send",            qualified_name: "requests.adapters.HTTPAdapter.send",file_path: "src/requests/adapters.py",   start_line: 350, end_line: 500, inbound_count: 2,  outbound_count: 8  },
    { id: "src/requests/models.py::Response",          kind: "class", name: "Response",        qualified_name: "requests.models.Response",          file_path: "src/requests/models.py",     start_line: 1,   end_line: 300, inbound_count: 10, outbound_count: 2  },
    { id: "src/requests/models.py::PreparedRequest",   kind: "class", name: "PreparedRequest", qualified_name: "requests.models.PreparedRequest",   file_path: "src/requests/models.py",     start_line: 300, end_line: 450, inbound_count: 4,  outbound_count: 6  },
    { id: "src/requests/api.py::get",                  kind: "func",  name: "get",             qualified_name: "requests.api.get",                  file_path: "src/requests/api.py",        start_line: 65,  end_line: 90,  inbound_count: 0,  outbound_count: 1  },
    { id: "src/requests/api.py::request",              kind: "func",  name: "request",         qualified_name: "requests.api.request",              file_path: "src/requests/api.py",        start_line: 14,  end_line: 60,  inbound_count: 1,  outbound_count: 1  },
    { id: "src/requests/exceptions.py::RequestException", kind: "class", name: "RequestException", qualified_name: "requests.exceptions.RequestException", file_path: "src/requests/exceptions.py", start_line: 1, end_line: 20, inbound_count: 2, outbound_count: 0 },
    { id: "src/requests/sessions.py",                  kind: "file",  name: "sessions.py",     qualified_name: "src/requests/sessions.py",          file_path: "src/requests/sessions.py",   start_line: 1,   end_line: 450, inbound_count: 2,  outbound_count: 5  },
    { id: "src/requests/adapters.py",                  kind: "file",  name: "adapters.py",     qualified_name: "src/requests/adapters.py",          file_path: "src/requests/adapters.py",   start_line: 1,   end_line: 550, inbound_count: 1,  outbound_count: 4  },
    { id: "pyproject.toml",                            kind: "config",name: "pyproject.toml",  qualified_name: "pyproject.toml",                    file_path: "pyproject.toml",             start_line: 1,   end_line: 40,  inbound_count: 0,  outbound_count: 0  },
  ],
  edges: [
    { src_id: "src/requests/api.py::get",                   dst_id: "src/requests/sessions.py::Session.get",      kind: "calls",   source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/api.py::request",               dst_id: "src/requests/sessions.py::Session.request",  kind: "calls",   source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/sessions.py::Session.request",  dst_id: "src/requests/adapters.py::HTTPAdapter.send", kind: "calls",   source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/sessions.py::Session.get",      dst_id: "src/requests/sessions.py::Session.request",  kind: "calls",   source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/adapters.py::HTTPAdapter.send", dst_id: "src/requests/models.py::Response",           kind: "calls",   source_tier: "scip",      confidence: 1.0 },
    { src_id: "src/requests/sessions.py::Session.request",  dst_id: "src/requests/models.py::PreparedRequest",    kind: "calls",   source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/sessions.py",                   dst_id: "src/requests/adapters.py",                   kind: "imports", source_tier: "ast_scope", confidence: 0.9 },
    { src_id: "src/requests/adapters.py::HTTPAdapter",      dst_id: "src/requests/exceptions.py::RequestException",kind: "inherits",source_tier: "ast_scope", confidence: 0.9 },
  ],
};
