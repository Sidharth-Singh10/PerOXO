"use client";

import type { Project } from "./api";
import { CopyButton } from "./copy-button";
import { Terminal } from "./icons";

export function IntegrationCard({ project }: { project: Project | null }) {
  const projectId = project?.id ?? "<project-id>";

  const snippet = [
    'curl -X POST "$PEROXO_AUTH_URL/generate-user-token" \\',
    '  -H "Content-Type: application/json" \\',
    '  --data "$(jq -n \\',
    `    --arg project_id "${projectId}" \\`,
    '    --arg user_id "user-123" \\',
    '    --arg secret_api_key "$PEROXO_API_KEY" \\',
    `    '{project_id: $project_id, user_id: $user_id, secret_api_key: $secret_api_key}')"`,
    "",
    '# -> { "user_token": "..." }   # pass this token to the WebSocket',
  ].join("\n");

  return (
    <div className="bezel integration-bezel">
      <div className="bezel-core integration-card">
        <div className="integration-head">
          <div>
            <span className="panel-kicker">Connection</span>
            <h2 className="integration-title">Server handshake</h2>
          </div>
          <span className="integration-icon" aria-hidden="true">
            <Terminal size={20} />
          </span>
        </div>

        <p className="integration-copy">
          Exchange the project&rsquo;s secret API key for a short-lived user token on your server. That
          token authenticates the WebSocket; it is not the dashboard&rsquo;s JWT session.
        </p>

        <div className="code-bezel">
          <div className="code-shell">
            <div className="code-head">
              <span>{project ? "cURL → user token" : "cURL → user token · preview"}</span>
              <CopyButton value={snippet} label="Copy integration snippet" tone="on-dark" />
            </div>
            <pre className="code">
              <code>{snippet}</code>
            </pre>
          </div>
        </div>

        <p className="micro-note">
          Keep the secret API key server-side. Rotating it blocks new token requests made with the old
          key; user tokens already issued expire on their own schedule.
        </p>
      </div>
    </div>
  );
}
