---
schema: handshake.indexed_spec.module@1
spec_version: "v02.235"
bundle_id: "master-spec-v02.235"
module_id: "05"
section_id: "5"
title: "5. Security & Observability"
source_baseline_version: "v02.182"
source_baseline_path: ".GOV/spec/history/Handshake_Master_Spec_v02.182.md"
source_body_original_sha256: "e3019d9565e98421293edf35dda918ea27e94fd61f7906aac758d8373948763c"
body_sha256: "fcdc306cf997a51f1189fd63a75d1c575dfde49599f81f8ccd33e4db01eb8f85"
metadata_rule: "frontmatter is machine metadata; body follows after this block"
---
# 5. Security & Observability

## 5.1 Plugin Architecture

**Why**  
Plugins transform a static application into a living platform. Understanding plugin architecture patternsâ€”both successful and cautionaryâ€”informs how to build extensibility that balances power with safety.

**What**  
Analyzes existing plugin systems (VS Code, Figma, Browser Extensions, Obsidian), designs manifest format with permission declarations, defines plugin types (automation, UI, AI tool), and specifies API patterns for registration and workspace access.
See Sections 10/11 for surface-specific hooks (Terminal/Monaco) and shared capability/sandbox/diagnostics contracts plugins must honor.

**Jargon**  
- **Plugin Manifest**: JSON file declaring plugin metadata, permissions, and contributions.
- **Contributes**: Section of manifest declaring what UI elements (commands, menus) the plugin adds.
- **Activation Events**: Triggers that cause a plugin to load (lazy loading).
- **Declarative Contributions**: UI elements defined in manifest rather than code (commands, menus, views).
- **Extension Host**: Separate process running plugin code (VS Code pattern).
- **Capability Model**: Permission system where plugins declare required access and users consent.

---

### 5.1.1 Why Plugins Matter

#### 5.1.1.1 The Power of Extensibility

**Plugins let your users (and you) add features without changing the core application.**

```
Without Plugins:
  â€¢ Every feature request requires core development
  â€¢ One-size-fits-all: everyone gets everything or nothing
  â€¢ Slow iteration: changes go through your release cycle
  â€¢ Limited: can only do what YOU thought of

With Plugins:
  â€¢ Users can add their own integrations
  â€¢ Personalization: each user's setup is unique
  â€¢ Community innovation: features you never imagined
  â€¢ Faster: plugins ship independently of core app
```

#### 5.1.1.2 Examples of Plugin Value

```
Your app with no plugins:
  â””â”€â”€ Basic AI chat + documents
  
Your app with plugins:
  â”œâ”€â”€ Todoist integration (someone's plugin)
  â”œâ”€â”€ Custom AI model loader (power user)
  â”œâ”€â”€ Citation manager (academic user)
  â”œâ”€â”€ Code formatter (developer)
  â”œâ”€â”€ Voice commands (accessibility)
  â””â”€â”€ [Hundreds more possibilities]
```

---

### 5.1.2 Learning from Existing Systems

#### 5.1.2.1 VS Code: The Gold Standard

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                VS CODE EXTENSION MODEL                       â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  Runtime:     Separate "Extension Host" process              â”‚
â”‚  Language:    JavaScript/TypeScript                          â”‚
â”‚  Manifest:    package.json with "contributes" section        â”‚
â”‚  Security:    No sandboxâ€”full Node.js access                â”‚
â”‚  Trust:       "Trust this publisher?" prompt                 â”‚
â”‚                                                              â”‚
â”‚  What they got right:                                        â”‚
â”‚    âœ“ Rich API for extending UI                              â”‚
â”‚    âœ“ Lazy loading (activation events)                       â”‚
â”‚    âœ“ Declarative contributions (commands, menus)            â”‚
â”‚    âœ“ Huge ecosystem (50,000+ extensions)                    â”‚
â”‚                                                              â”‚
â”‚  What we'd do differently:                                   â”‚
â”‚    â€¢ Add sandboxing (they have none)                        â”‚
â”‚    â€¢ Require permission declarations                        â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.1.2.2 Figma: Security-First

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                   FIGMA PLUGIN MODEL                         â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  Runtime:     Sandboxed JavaScript (no DOM, no XHR)          â”‚
â”‚  UI:          Separate iframe for plugin UI                  â”‚
â”‚  API:         Only Figma document access via figma.*         â”‚
â”‚  Network:     Must whitelist domains in manifest             â”‚
â”‚                                                              â”‚
â”‚  What they got right:                                        â”‚
â”‚    âœ“ True sandboxâ€”plugins can't escape                      â”‚
â”‚    âœ“ UI separated from logic                                â”‚
â”‚    âœ“ Explicit network permissions                           â”‚
â”‚    âœ“ User can cancel runaway plugins                        â”‚
â”‚                                                              â”‚
â”‚  What we'd adapt:                                            â”‚
â”‚    â€¢ Similar sandbox model                                   â”‚
â”‚    â€¢ Manifest-declared network permissions                   â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.1.2.3 Browser Extensions: Permission Model

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚             BROWSER EXTENSION MODEL (Manifest V3)            â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  Key Innovation: Explicit permissions                        â”‚
â”‚                                                              â”‚
â”‚  manifest.json:                                              â”‚
â”‚  {                                                           â”‚
â”‚    "permissions": ["storage", "tabs"],                      â”‚
â”‚    "host_permissions": ["https://api.example.com/*"]        â”‚
â”‚  }                                                           â”‚
â”‚                                                              â”‚
â”‚  User sees at install:                                       â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”                   â”‚
â”‚  â”‚ "MyExtension" wants to:              â”‚                   â”‚
â”‚  â”‚ â€¢ Read and change your browsing data â”‚                   â”‚
â”‚  â”‚   on api.example.com                 â”‚                   â”‚
â”‚  â”‚ â€¢ Store data locally                 â”‚                   â”‚
â”‚  â”‚                                      â”‚                   â”‚
â”‚  â”‚  [Add Extension]  [Cancel]           â”‚                   â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜                   â”‚
â”‚                                                              â”‚
â”‚  What we'd copy:                                             â”‚
â”‚    âœ“ Manifest-declared permissions                          â”‚
â”‚    âœ“ User consent at install                                â”‚
â”‚    âœ“ Clear permission descriptions                          â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.1.2.4 Obsidian: Cautionary Tale

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                   OBSIDIAN PLUGIN MODEL                      â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  Runtime:     Main Electron process (no isolation!)          â”‚
â”‚  Access:      Full Node.jsâ€”plugins can do ANYTHING          â”‚
â”‚  Trust:       Community ratings + open source review         â”‚
â”‚                                                              â”‚
â”‚  âš ï¸ Security Issue:                                         â”‚
â”‚  "Obsidian plugins have all the same permissions you do     â”‚
â”‚  to read/write all the files in your vault"                 â”‚
â”‚                                                              â”‚
â”‚  A malicious plugin could:                                   â”‚
â”‚    â€¢ Read any file on your computer                         â”‚
â”‚    â€¢ Send data to external servers                          â”‚
â”‚    â€¢ Install malware                                         â”‚
â”‚    â€¢ Encrypt your files (ransomware)                        â”‚
â”‚                                                              â”‚
â”‚  What NOT to copy:                                           â”‚
â”‚    âœ— No sandboxing                                          â”‚
â”‚    âœ— Full system access                                     â”‚
â”‚    âœ— Trust based only on community review                   â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.1.3 Plugin Manifest & Registration

#### 5.1.3.1 Plugin Manifest Format

```json
{
  "manifestVersion": 1,
  "id": "com.example.my-plugin",
  "name": "My Awesome Plugin",
  "version": "1.2.3",
  "description": "Does something useful",
  "author": "Your Name",
  "homepage": "https://github.com/you/plugin",
  
  "minAppVersion": "2.0.0",
  "main": "dist/index.js",
  "ui": "dist/ui.html",
  
  "type": ["automation", "ui"],
  
  "permissions": {
    "readData": ["documents", "boards"],
    "writeData": ["documents"],
    "filesystem": false,
    "network": ["https://api.myservice.com"],
    "ai": {
      "models": ["local"],
      "maxTokensPerDay": 10000
    }
  },
  
  "contributes": {
    "commands": [
      {
        "id": "myplugin.doThing",
        "title": "Do the Thing",
        "shortcut": "Ctrl+Shift+T"
      }
    ],
    "menus": [
      {
        "location": "tools",
        "items": [{ "command": "myplugin.doThing" }]
      }
    ]
  }
}
```

#### 5.1.3.2 Key Manifest Sections Explained

| Section | Purpose |
|---------|---------|
| `id` | Unique identifier (reverse domain style) |
| `main` | Entry point JavaScript file |
| `ui` | Optional HTML file for plugin UI panel |
| `permissions` | What the plugin is allowed to access |
| `contributes` | What UI elements the plugin adds |

---

### 5.1.4 Plugin Types & Categories

#### 5.1.4.1 Three Main Categories

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                      PLUGIN TYPES                            â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  1. AUTOMATION PLUGINS                                       â”‚
â”‚     â€¢ Background tasks and macros                           â”‚
â”‚     â€¢ Triggered by events or commands                       â”‚
â”‚     â€¢ May not have UI                                        â”‚
â”‚     Example: "Auto-backup to Dropbox"                       â”‚
â”‚                                                              â”‚
â”‚  2. UI PLUGINS                                               â”‚
â”‚     â€¢ Add panels, views, or widgets                         â”‚
â”‚     â€¢ Render custom interfaces                               â”‚
â”‚     â€¢ Interact with user directly                           â”‚
â”‚     Example: "Kanban board view"                            â”‚
â”‚                                                              â”‚
â”‚  3. AI TOOL PLUGINS                                          â”‚
â”‚     â€¢ Add new AI capabilities                               â”‚
â”‚     â€¢ May integrate external models or APIs                 â”‚
â”‚     â€¢ Often combine UI + automation                         â”‚
â”‚     Example: "AI image generator", "Translation tool"       â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.1.5 API Design Patterns

#### 5.1.5.1 Registration API Example

```javascript
// Plugin code (index.js)
export function activate(api) {
  // Register a command
  api.registerCommand("myplugin.sayHello", {
    title: "Say Hello",
    handler: async () => {
      api.showNotification("Hello from my plugin!");
    }
  });
  
  // Register a view
  api.registerView("myplugin.dashboard", {
    title: "My Dashboard",
    location: "sidebar",
    render: (container) => {
      container.innerHTML = "<h1>Dashboard</h1>";
    }
  });
  
  // Subscribe to events
  api.onDocumentSaved((doc) => {
    console.log("Document saved:", doc.id);
  });
}

export function deactivate() {
  // Cleanup when plugin is disabled
}
```

#### 5.1.5.2 Workspace Data API

```javascript
// Reading data
const docs = await api.workspace.query({
  type: "document",
  where: { tags: { contains: "important" } },
  limit: 10
});

// Writing data
await api.workspace.update("document", docId, {
  title: "New Title"
});

// Subscribing to changes
api.workspace.onDidChange((change) => {
  if (change.type === "document") {
    // Handle document change
  }
});
```

#### 5.1.5.3 Key Design Principles

ðŸ“Œ **Explicit Registration:** Plugins declare what they contribute via manifest AND register at runtime

ðŸ“Œ **Namespaced:** All plugin commands/views prefixed with plugin ID (`myplugin.command`)

ðŸ“Œ **Promise-based:** All async operations return Promises

ðŸ“Œ **Observable:** Plugins can subscribe to app events

ðŸ“Œ **Permission-gated:** API calls check permissions before executing

---

**Key Takeaways**  
- Plugins transform applications into platforms with community innovation and personalization.
- VS Code shows rich APIs and lazy loading; Figma shows true sandboxing; Browser extensions show permission models.
- Obsidian is a cautionary tale: no sandboxing means plugins can do anything, including ransomware.
- Plugin manifest declares metadata, permissions, and UI contributions; user consents at install.
- Three plugin types: automation (background tasks), UI (views/widgets), AI tools (model integrations).
- API design: explicit registration, namespaced commands, promise-based, observable, permission-gated.

---

### 5.1.6 Shared plugin platform and portable module adapters

[HSK-PLG-001] Platform ownership. Handshake owns one plugin manifest, registration, distribution, lifecycle and consent platform across product modules. Studio contributes typed domain adapters and UI projections to that platform; it MUST NOT create a second plugin registry, marketplace, permission engine, sandbox, scheduler, database or private document authority. The inspected MEX registry/adapter and capability/tool gates in 11.8 are integration owners, not proof that plugin install/update/uninstall already exists. The missing lifecycle is an explicit shared-platform implementation prerequisite.

[HSK-PLG-002] Provider boundaries. Same-build Rust integrations use typed trait ports. Rust struct layout and trait objects MUST NOT be advertised as a stable dynamic-library ABI. Independently distributed non-realtime guests use versioned interface contracts, with Component Model/WIT as the selected contract form and a separately selected bounded runtime provider. Existing core-Wasm extensions use explicit compatibility adapters; a core-Wasm binary is not a Component/WIT implementation. Native CLAP/VST3 audio integrations remain specialized isolated providers with explicit OS, architecture, ABI, thread and lifecycle matrices. Selecting an interface does not select or prove an execution engine.

[HSK-PLG-003] Manifest binding. Identity, version, installed-content digest, supported host/interface versions, permissions and typed contributions MUST bind the executable package. Quarantine untrusted packages; executable probing requires an authorized bounded isolation provider. The manifest examples above remain descriptive compatibility input, not permission grants or an exhaustive native-provider schema.

[HSK-PLG-004] Lifecycle. The shared owner MUST implement install, verify, activate with current consent, invoke, revoke, drain, update/rollback and uninstall. Lease epochs fence stale completions; accepted durable outcomes reconcile before retirement. Package or scope changes MUST NOT automatically inherit old grants.

[HSK-PLG-005] Current authority. Invocation and restricted receipt lookup MUST recheck authenticated principal, resource, action and revocation epoch. Manifest declarations, copied grants and caller-authored approval fields are insufficient. Mutations enter the existing host proposal/validation/promotion owner, including the authenticated evidence requirements of [STU-CON-011].

[HSK-PLG-006] Aggregate admission. Charge executable/module bytes, workers/processes/stores/instances, waiting producers, queued bytes, retained generations, device use and reclamation capacity before admission. Reserve cancellation/completion service. Retain permits until actual retirement, not merely request cancellation.

[HSK-PLG-007] Durable state. Mutations MUST use payload/precondition-bound idempotency and atomic host event/receipt commit. Plugin document data obeys existing undo, export and privacy rules. Scoped KV state uses canonical host authority; it MUST NOT contain secrets, shadow document state or an additional database.

[HSK-PLG-008] Portable ports. Versioned host-neutral interfaces cover capabilities, jobs/resources, artifacts, document proposals/snapshots, typed errors, UI contributions, observations and manual/recovery help. No Handshake storage, GUI, implementation or live-grant types cross that seam. A second host supplies equivalent authority and enforcement or reports unsupported; it MUST NOT copy grants or embed a hidden Handshake database. Portability proof does not replace actual Handshake production acceptance.

[HSK-PLG-009] Shared UI and model surface. Isolated typed contributions use stable namespaced controls and bounded messages. Extend existing shared controls before adding near-identical assets. Argus exposes identity/version, state, budget and errors under current grants, without secret payloads. The product manual exposes discovery, invocation, cancellation and recovery through the same command owner.

[HSK-PLG-010] Native discovery. Vendor probing executes code; it is not passive metadata reading. Separate bounded isolated discovery from activation, record crash/hang containment and architecture/ABI negotiation, and reject when isolation is unavailable. Ambient directory scans or silent in-process fallback are prohibited.

[HSK-PLG-011] Realtime boundary. Realtime callbacks MUST NOT block, allocate, drain unbounded commands, log through general recorders, save foreign state or destroy thread-affine resources. Off-callback state capture is versioned, deadline/byte bounded and reports complete/partial/unavailable. Reserve reclamation before transfer.

[HSK-PLG-012] Quiescent retirement. Update/uninstall stops admission, revokes/fences, resolves accepted outcomes and retires instances on permitted threads. Borrowed code/snapshots remain valid until actual quiescence; libraries, stores and processes release only then. Shared global registries require bounded explicit ownership.

[HSK-PLG-013] Pool isolation. Partition guest instances/state by principal, resource, grant, artifact and state version. Use fresh instances across trust boundaries unless complete reset is independently proved. Retained buffers remain classified and charged; reauthorize dispatch and promotion. Revoked output cannot become durable authority.

[HSK-PLG-014] Failed spawn ownership. Failure to register an actually created child, record its ledger START, or update decorator state MUST retain cleanup ownership or compensate by bounded stop/reap with a typed cleanup failure. An error response does not prove absence of a live child. The shared sandbox owner reconciles process lifetime.

[HSK-PLG-015] Host-call limits. Host imports have independently enforced deadlines, cancellation and byte limits. VM fuel/epoch interruption cannot preempt blocking host code. Use bounded chunks or opaque resources; unsupported thread/shared-memory/import profiles reject before execution.

[HSK-PLG-016] Event dispatch. Preserve exact closed contribution/event enums and negotiate schemas. Bound asynchronous subscription dispatch, causal depth, replay deduplication and output proposals. Never synchronously reenter while host locks are held. Coalesce only replaceable uncommitted previews; accepted edits and exports remain lossless.

[HSK-PLG-017] Native execution matrix. Native discovery and untrusted execution require supported OS isolation and approved content-hashed resource paths. A preallocated audio bridge declares measured latency, ahead-of-time buffers, deadline bypass/silence policy and quiet UI/headless support. Unsupported foreign UI is explicit; automated invocation MUST NOT raise vendor windows. Native editor embedding, accessibility and Argus inspection are separate proof rows from DSP/headless operation.

[HSK-PLG-018] State completeness. Capture/restore reports each instance and component/controller phase. Empty defaults or ignored errors MUST NOT assert completeness. Preserve prior required state on capture failure; validate artifact/schema/version and aggregate bytes before promotion.

[HSK-PLG-019] Revoked private data. Destroy or make retained private buffers/state inaccessible within a bounded retirement deadline, including idle pools. Changing a capability list does not revoke already copied bytes. Permits remain charged until retirement is confirmed.

[HSK-PLG-020] Foundation and consumer proof. Every Studio asset module and its portable platform adapter MUST expose a meaningful executable minimum, rejected/unsupported paths, resource bounds and asset-local inspection/manual consumer before domain asset features begin. This does not require the entire Handshake platform or WP-KERNEL-012 implementation to precede isolated asset development. Actual shared lifecycle, authorization, sandbox, canonical-state, Argus and UserManual consumers remain mandatory separate acceptance before dependent plugin activation or Handshake embedding; portable adapter proof cannot fulfill them. A second-host harness proves portability only.

## 5.2 Sandboxing & Security

**Why**  
Plugins are a major attack vector. Without sandboxing, any plugin can read files, steal data, or install malware. This section specifies how to run untrusted code safely.

**What**  
Explains why sandboxing is essential, compares sandboxing technologies (WASM, Pyodide, OS subprocess, containers), defines permission categories (filesystem, network, AI, workspace), and recommends a phased security architecture.
Cross-ref: Section 11.2 defines policy vs hard isolation defaults; Section 10.1 documents terminal sandbox expectations.

**Jargon**  
- **Sandbox**: Isolated environment that restricts what code can do.
- **WASM (WebAssembly)**: Binary instruction format that runs in a secure sandbox with no system access unless explicitly granted.
- **Pyodide**: Full Python interpreter compiled to WASM, enabling Python plugins with sandbox security.
- **seccomp/AppArmor/AppContainer**: OS-level sandboxing mechanisms (Linux/Windows).
- **Capability Model**: Security pattern where code receives explicit permission tokens for specific resources.
- **Default Deny**: Security stance where nothing is permitted unless explicitly granted.

---

### 5.2.1 Why Sandbox Untrusted Code

#### 5.2.1.1 The Risk

**Any code you run can do anything your user can do** (unless sandboxed).

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚              WHAT UNSANDBOXED CODE CAN DO                    â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  âš ï¸ A malicious plugin WITHOUT sandboxing could:            â”‚
â”‚                                                              â”‚
â”‚  â€¢ Read ANY file on the computer                            â”‚
â”‚    - Browser passwords                                       â”‚
â”‚    - SSH keys                                                â”‚
â”‚    - Financial documents                                     â”‚
â”‚                                                              â”‚
â”‚  â€¢ Send data to external servers                            â”‚
â”‚    - Steal personal information                             â”‚
â”‚    - Exfiltrate business documents                          â”‚
â”‚                                                              â”‚
â”‚  â€¢ Modify or delete files                                   â”‚
â”‚    - Ransomware (encrypt and demand payment)                â”‚
â”‚    - Destroy data                                            â”‚
â”‚                                                              â”‚
â”‚  â€¢ Install malware                                          â”‚
â”‚    - Keyloggers                                              â”‚
â”‚    - Cryptocurrency miners                                   â”‚
â”‚                                                              â”‚
â”‚  This is NOT hypotheticalâ€”it happens regularly              â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.2.1.2 Defense Layers

```
Security = Multiple Layers

Layer 1: PERMISSION MODEL
  â€¢ Plugin declares what it needs
  â€¢ User consents at install
  â€¢ App only grants what was approved

Layer 2: SANDBOX
  â€¢ Plugin code runs in isolation
  â€¢ Cannot access system outside sandbox
  â€¢ Even if code is malicious, damage is limited

Layer 3: REVIEW PROCESS
  â€¢ Marketplace review before listing
  â€¢ Automated security scanning
  â€¢ Community reporting

Layer 4: MONITORING
  â€¢ Track plugin behavior
  â€¢ Alert on suspicious activity
  â€¢ Ability to remotely disable malicious plugins
```

---

### 5.2.2 Sandboxing Technologies Compared

#### 5.2.2.1 Overview Table

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚ Technology   â”‚ Security   â”‚ Performance â”‚ Complexity   â”‚ Best For     â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚ WASM         â”‚ â­â­â­â­â­    â”‚ â­â­â­â­      â”‚ â­â­â­ Medium  â”‚ Most plugins â”‚
â”‚ Pyodide      â”‚ â­â­â­â­â­    â”‚ â­â­â­        â”‚ â­â­â­ Medium  â”‚ Python AI    â”‚
â”‚ OS Subprocessâ”‚ â­â­â­â­      â”‚ â­â­â­â­â­     â”‚ â­â­ Complex  â”‚ Legacy code  â”‚
â”‚ Containers   â”‚ â­â­â­â­â­    â”‚ â­â­          â”‚ â­ Very High  â”‚ Heavy/risky  â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.2.2.2 WebAssembly (WASM) â€” Recommended

**What it is:** A binary instruction format that runs in a secure sandbox.

```
â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•
                    CORE CONCEPT: WASM Sandbox
â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•

  Plugin code compiles to WASM (from Rust, C++, AssemblyScript)
  
  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
  â”‚                    YOUR APPLICATION                      â”‚
  â”‚                                                          â”‚
  â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”    â”‚
  â”‚  â”‚              WASM SANDBOX                        â”‚    â”‚
  â”‚  â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”  â”‚    â”‚
  â”‚  â”‚  â”‚         PLUGIN CODE                       â”‚  â”‚    â”‚
  â”‚  â”‚  â”‚  â€¢ Cannot access filesystem               â”‚  â”‚    â”‚
  â”‚  â”‚  â”‚  â€¢ Cannot make network requests           â”‚  â”‚    â”‚
  â”‚  â”‚  â”‚  â€¢ Cannot read memory outside sandbox     â”‚  â”‚    â”‚
  â”‚  â”‚  â”‚  â€¢ Can ONLY call functions YOU expose     â”‚  â”‚    â”‚
  â”‚  â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜  â”‚    â”‚
  â”‚  â”‚                                                  â”‚    â”‚
  â”‚  â”‚  Exposed Functions (your API):                  â”‚    â”‚
  â”‚  â”‚  â€¢ readDocument(id) â†’ document                  â”‚    â”‚
  â”‚  â”‚  â€¢ saveDocument(id, content)                    â”‚    â”‚
  â”‚  â”‚  â€¢ showUI(html)                                 â”‚    â”‚
  â”‚  â”‚  â€¢ [nothing elseâ€”no system access]             â”‚    â”‚
  â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜    â”‚
  â”‚                                                          â”‚
  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜

â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•
```

**Why WASM is secure:**
- Memory is completely isolated (can't read/write outside sandbox)
- No system calls unless explicitly provided
- Even buggy code can't escape
- Industry-proven (used by Figma, Cloudflare, etc.)

**Performance:**
- Near-native speed (JIT compiled)
- Fast startup (milliseconds)
- Small overhead

#### 5.2.2.3 Pyodide (Python in WASM)

**What it is:** Full Python interpreter compiled to WASM.

```
Pyodide gives you Python plugins with WASM security.

Pros:
  âœ“ Full Python ecosystem (numpy, pandas, etc.)
  âœ“ Inherits WASM sandbox properties
  âœ“ Plugin authors write normal Python

Cons:
  âœ— Slower than native Python
  âœ— Large initial download (~10MB+)
  âœ— Startup time can be significant
```

**Best for:** AI/data plugins that need Python libraries.

#### 5.2.2.4 OS Subprocess Sandboxing

**What it is:** Running plugins as separate OS processes with restricted permissions.

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                 OS-LEVEL SANDBOXING                          â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  Main App                    Plugin Process                  â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”              â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”   â”‚
â”‚  â”‚           â”‚  IPC/Pipes   â”‚ Restricted by:            â”‚   â”‚
â”‚  â”‚   Your    â”‚â—„â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â–ºâ”‚ â€¢ seccomp (Linux)         â”‚   â”‚
â”‚  â”‚   App     â”‚              â”‚ â€¢ AppArmor (Linux)        â”‚   â”‚
â”‚  â”‚           â”‚              â”‚ â€¢ sandbox-exec (macOS)    â”‚   â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜              â”‚ â€¢ AppContainer (Windows)  â”‚   â”‚
â”‚                             â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜   â”‚
â”‚                                                              â”‚
â”‚  Can block:                                                  â”‚
â”‚    â€¢ File access outside allowed paths                      â”‚
â”‚    â€¢ Network access                                          â”‚
â”‚    â€¢ Process spawning                                        â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.2.3 Permission Models

#### 5.2.3.1 Capability Categories

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                  PERMISSION CATEGORIES                       â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  FILESYSTEM SCOPES                                           â”‚
â”‚  â”œâ”€â”€ fs.read[/workspace/*]     Read specific paths          â”‚
â”‚  â”œâ”€â”€ fs.write[/workspace/out]  Write to specific paths      â”‚
â”‚  â””â”€â”€ fs.none                   No filesystem access         â”‚
â”‚                                                              â”‚
â”‚  NETWORK SCOPES                                              â”‚
â”‚  â”œâ”€â”€ net.none                  No network (default)         â”‚
â”‚  â”œâ”€â”€ net.host[api.example.com] Specific domains only        â”‚
â”‚  â””â”€â”€ net.any                   Unrestricted (dangerous)     â”‚
â”‚                                                              â”‚
â”‚  AI/MODEL SCOPES                                             â”‚
â”‚  â”œâ”€â”€ ai.none                   Cannot use AI                â”‚
â”‚  â”œâ”€â”€ ai.local                  Local models only            â”‚
â”‚  â”œâ”€â”€ ai.cloud                  Can call cloud APIs          â”‚
â”‚  â””â”€â”€ ai.budget[10000]          Token limit per day          â”‚
â”‚                                                              â”‚
â”‚  WORKSPACE DATA SCOPES                                       â”‚
â”‚  â”œâ”€â”€ workspace.read            Read documents/boards        â”‚
â”‚  â”œâ”€â”€ workspace.write           Modify data                  â”‚
â”‚  â””â”€â”€ workspace.none            No access to user data       â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.2.3.2 Install-Time Permission Dialog

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                                                              â”‚
â”‚  Install "AI Writing Assistant"?                            â”‚
â”‚                                                              â”‚
â”‚  This plugin requests:                                       â”‚
â”‚                                                              â”‚
â”‚  ðŸ“ Read your documents                                      â”‚
â”‚     To analyze and improve your writing                     â”‚
â”‚                                                              â”‚
â”‚  ðŸŒ Network access to api.grammarly.com                     â”‚
â”‚     To check grammar and spelling                           â”‚
â”‚                                                              â”‚
â”‚  ðŸ¤– Use local AI models                                      â”‚
â”‚     To generate writing suggestions                         â”‚
â”‚                                                              â”‚
â”‚  â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€              â”‚
â”‚                                                              â”‚
â”‚  âš ï¸ This plugin cannot:                                     â”‚
â”‚     â€¢ Access files outside your workspace                   â”‚
â”‚     â€¢ Access other websites                                 â”‚
â”‚     â€¢ Modify system settings                                â”‚
â”‚                                                              â”‚
â”‚         [Cancel]                [Install]                   â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.2.4 Recommended Security Architecture

```
â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•
                    DECISION POINT: Security Architecture
â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•

RECOMMENDED: WASM-First with Permission Model

Phase 1 (Internal Plugins):
  â””â”€â”€ Simple process isolation
      â€¢ Run plugins as subprocesses
      â€¢ Limit via OS mechanisms where easy
      â€¢ Internal plugins are trusted (from your team)

Phase 2 (Community Plugins):
  â””â”€â”€ WASM sandbox for all third-party code
      â€¢ Compile plugins to WASM
      â€¢ Expose only necessary APIs
      â€¢ Manifest-declared permissions
      â€¢ User consent dialog at install

Phase 3 (Marketplace):
  â””â”€â”€ Full security pipeline
      â€¢ Automated security scanning
      â€¢ Manual review for sensitive permissions
      â€¢ Code signing
      â€¢ Remote disable capability

DEFAULT STANCE: Deny Everything
  â€¢ No filesystem access by default
  â€¢ No network by default
  â€¢ No AI access by default
  â€¢ Plugin must request; user must grant

â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•
```

---

**Key Takeaways**  
- Unsandboxed plugins can read any file, steal data, install malware, or ransomware your files.
- Defense requires multiple layers: permission model + sandbox + review process + monitoring.
- WASM provides strong, proven isolation with near-native performanceâ€”recommended for most plugins.
- Permission categories: filesystem, network, AI/models, workspace dataâ€”each with scoped grants.
- Default deny: plugins get nothing unless they request it in manifest and user approves.
- Phased approach: start with subprocess isolation for internal plugins, add WASM for community plugins.

---

### 5.2.5 Mechanical Runner Sandbox
- Mechanical engines run via a constrained runner: explicit allowlist per engine, resource limits (CPU/GPU/mem/time), and capability gates (file/process/network/device).
- Log command, params, cwd, exit code, stdout/stderr, artifact hashes; refuse/abort when capability is missing or bounds exceeded.
- Provide refusal paths and tests to ensure engines cannot bypass Workflow/Flight Recorder or capabilities.
- [ADD v02.186] The constrained runner is implemented over the `SandboxAdapter` trait (§3.5) and every spawned process is recorded in the `ProcessOwnershipLedger` (§5.7); see those sections for the normative contract.

## 5.3 AI Observability

**Why**  
AI systems are probabilisticâ€”the same input can produce different outputs. Traditional debugging doesn't apply. This section defines what to monitor and how to debug AI behavior.

**What**  
Explains why AI needs different observability, defines key metrics (performance, resource, quality, cost), compares tools (OpenTelemetry + Prometheus vs Langfuse vs LangSmith), covers privacy-sensitive logging, and provides dashboard/instrumentation examples.
See Sections 10/11 for terminal/editor Flight Recorder events, diagnostics schema, and capability-linked logging policies.

**Jargon**  
- **Observability**: The ability to understand internal system state from external outputs (metrics, logs, traces).
- **OpenTelemetry (OTel)**: Vendor-neutral standard for collecting metrics, logs, and traces.
- **Prometheus**: Time-series database for storing metrics.
- **Grafana**: Visualization tool for metrics dashboards.
- **Langfuse**: Open-source LLM observability platform (self-hostable).
- **Trace**: End-to-end record of a request's path through the system.
- **Span**: A single unit of work within a trace.

---

### 5.3.1 What to Monitor in AI Apps

#### 5.3.1.1 Why AI Needs Different Observability

**Traditional apps are deterministic; AI apps are probabilistic.** The same input might produce different outputs. This makes debugging harder.

```
Traditional App:
  Input: login("user", "pass")
  Output: Always same result (success or specific error)
  
AI App:
  Input: "Write me a poem about cats"
  Output: Different poem every time
  Problem: How do you know if it's working "correctly"?
```

#### 5.3.1.2 Key Metrics to Track

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                    AI OBSERVABILITY METRICS                  â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  PERFORMANCE METRICS                                         â”‚
â”‚  â”œâ”€â”€ Latency (p50, p95, p99)   How long requests take       â”‚
â”‚  â”œâ”€â”€ Tokens per second         Throughput measure           â”‚
â”‚  â”œâ”€â”€ Time to first token       Perceived responsiveness     â”‚
â”‚  â””â”€â”€ Queue depth               Backlog of requests          â”‚
â”‚                                                              â”‚
â”‚  RESOURCE METRICS                                            â”‚
â”‚  â”œâ”€â”€ GPU memory usage          Are we close to OOM?         â”‚
â”‚  â”œâ”€â”€ GPU utilization %         Is GPU being used?           â”‚
â”‚  â”œâ”€â”€ CPU/RAM usage             System health                â”‚
â”‚  â””â”€â”€ Model load/unload events  Memory management working?   â”‚
â”‚                                                              â”‚
â”‚  QUALITY SIGNALS                                             â”‚
â”‚  â”œâ”€â”€ Error rate                Model failures               â”‚
â”‚  â”œâ”€â”€ Retry rate                Had to try again             â”‚
â”‚  â”œâ”€â”€ Fallback rate             Localâ†’cloud switches         â”‚
â”‚  â”œâ”€â”€ User feedback             Thumbs up/down               â”‚
â”‚  â””â”€â”€ Task completion           Did user accomplish goal?    â”‚
â”‚                                                              â”‚
â”‚  COST METRICS (if using cloud APIs)                         â”‚
â”‚  â”œâ”€â”€ Tokens consumed           Input + output               â”‚
â”‚  â”œâ”€â”€ API spend                 Actual money                 â”‚
â”‚  â””â”€â”€ Local vs cloud ratio      How much offloaded?         â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.3.2 Tools Comparison

#### 5.3.2.1 Overview

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚ Tool        â”‚ Type           â”‚ Local-First? â”‚ Best For      â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¼â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚ OTel+Prom   â”‚ General obs.   â”‚ âœ“ Yes        â”‚ Core metrics  â”‚
â”‚ Langfuse    â”‚ LLM-specific   â”‚ Self-hosted  â”‚ Full tracing  â”‚
â”‚ LangSmith   â”‚ LLM-specific   â”‚ Cloud only   â”‚ LangChain     â”‚
â”‚ Helicone    â”‚ LLM proxy      â”‚ Self-hosted  â”‚ Caching       â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”´â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.3.2.2 OpenTelemetry + Prometheus + Grafana â€” Recommended Core

**What it is:** Industry-standard observability stack.

```
The "boring but reliable" choice:

â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                                                              â”‚
â”‚  Your App â”€â”€â–º OpenTelemetry â”€â”€â–º Prometheus â”€â”€â–º Grafana     â”‚
â”‚  (metrics)    (collection)      (storage)     (dashboards) â”‚
â”‚                                                              â”‚
â”‚  Also:                                                       â”‚
â”‚  Your App â”€â”€â–º OTel â”€â”€â–º Jaeger/Tempo â”€â”€â–º Grafana            â”‚
â”‚  (traces)                (storage)      (visualization)     â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

**Pros:**
- â­ Fully localâ€”no data leaves your machine
- â­ Vendor-neutral standard
- â­ Works with any Handshake-owned backend or explicit compatibility adapter that exposes metrics
- â­ Flexibleâ€”you define what to track

**Cons:**
- âš ï¸ No LLM-specific features out of box
- âš ï¸ Must design your own metrics/spans
- âš ï¸ Setup requires several components

#### 5.3.2.3 Langfuse â€” Best LLM-Specific (Self-Hosted)

**What it is:** Open-source LLM observability platform.

```
Langfuse tracks:
  â€¢ Every prompt and response
  â€¢ Token counts and costs
  â€¢ Latency breakdowns
  â€¢ Tool calls within agents
  â€¢ User feedback
```

**Pros:**
- â­ Open-source, self-hostable
- â­ Purpose-built for LLM debugging
- â­ Tracks costs and tokens automatically
- â­ Integrates via OpenTelemetry

**Cons:**
- âš ï¸ Requires running Postgres + Langfuse server
- âš ï¸ Heavier setup than plain OTel

---

### 5.3.3 Privacy-Sensitive Logging

#### 5.3.3.1 The Problem

**LLM logs contain user prompts, which may contain sensitive information.**

```
Example dangerous log:

{
  "timestamp": "2024-01-15T10:30:00Z",
  "prompt": "Write an email to john.doe@company.com about 
             my salary negotiation. My current salary is 
             $85,000 and I want to ask for $100,000",
  "response": "..."
}

This log contains:
  â€¢ Email address (PII)
  â€¢ Salary information (sensitive)
  â€¢ Professional context (private)
```

#### 5.3.3.2 Best Practices

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                PRIVACY-SAFE LOGGING                          â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  1. REDACT BEFORE LOGGING                                    â”‚
â”‚     â€¢ Use regex/libraries to detect PII                     â”‚
â”‚     â€¢ Replace: "john.doe@company.com" â†’ "[EMAIL]"           â”‚
â”‚     â€¢ Tools: llm-guard Anonymize scanner                    â”‚
â”‚                                                              â”‚
â”‚  2. LOG METADATA, NOT CONTENT                                â”‚
â”‚     Good: { task: "email_draft", tokens_in: 50, success: T }â”‚
â”‚     Bad:  { prompt: "Write email to john...", ... }         â”‚
â”‚                                                              â”‚
â”‚  3. SAMPLE, DON'T LOG EVERYTHING                             â”‚
â”‚     â€¢ Log 10% of interactions for debugging                 â”‚
â”‚     â€¢ Full logs only with explicit user consent             â”‚
â”‚                                                              â”‚
â”‚  4. SHORT RETENTION                                          â”‚
â”‚     â€¢ Delete detailed logs after 7-30 days                  â”‚
â”‚     â€¢ Keep aggregated metrics longer                        â”‚
â”‚                                                              â”‚
â”‚  5. LOCAL ONLY                                               â”‚
â”‚     â€¢ Never send raw prompts to cloud services              â”‚
â”‚     â€¢ If cloud needed, anonymize first                      â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.3.3.3 Safe Logging Schema

```json
{
  "timestamp": "2024-01-15T10:30:00Z",
  "task_type": "email_draft",
  "agent": "writing_assistant",
  "model": "mistral-7b",
  "tokens_in": 50,
  "tokens_out": 120,
  "latency_ms": 850,
  "success": true,
  "error": null,
  "pii_detected": false,
  "user_feedback": null
}
```

Note: No actual prompt or response content logged.

---

### 5.3.4 Metrics & Dashboards

#### 5.3.4.1 Essential Dashboard Panels

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                    GRAFANA DASHBOARD                         â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  ROW 1: HEALTH AT A GLANCE                                   â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â” â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â” â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”            â”‚
â”‚  â”‚ Requests/minâ”‚ â”‚ Error Rate  â”‚ â”‚ p95 Latency â”‚            â”‚
â”‚  â”‚    42       â”‚ â”‚   0.5%      â”‚ â”‚   850ms     â”‚            â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜ â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜ â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜            â”‚
â”‚                                                              â”‚
â”‚  ROW 2: LATENCY OVER TIME                                    â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”           â”‚
â”‚  â”‚  â”€â”€â”€â”€p50   â”€â”€â”€â”€p95   â”€â”€â”€â”€p99                 â”‚           â”‚
â”‚  â”‚     â•­â”€â”€â”€â”€â”€â”€â•®      â•­â”€â”€â”€â”€â”€â”€â”€â”€â”€â•®                â”‚           â”‚
â”‚  â”‚  â”€â”€â”€â•¯      â•°â”€â”€â”€â”€â”€â”€â•¯         â•°â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€    â”‚           â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜           â”‚
â”‚                                                              â”‚
â”‚  ROW 3: RESOURCES                                            â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â” â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”          â”‚
â”‚  â”‚ GPU Memory           â”‚ â”‚ GPU Utilization      â”‚          â”‚
â”‚  â”‚ â–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–‘â–‘â–‘ 75%    â”‚ â”‚ â–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–ˆâ–‘â–‘â–‘â–‘ 67%     â”‚          â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜ â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜          â”‚
â”‚                                                              â”‚
â”‚  ROW 4: BY MODEL                                             â”‚
â”‚  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”           â”‚
â”‚  â”‚ Model      â”‚ Requests â”‚ Avg Latency â”‚ Errors â”‚           â”‚
â”‚  â”‚ mistral-7b â”‚ 1,234    â”‚ 340ms       â”‚ 0.2%   â”‚           â”‚
â”‚  â”‚ codellama  â”‚ 567      â”‚ 520ms       â”‚ 0.8%   â”‚           â”‚
â”‚  â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜           â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.3.4.2 Instrumentation Example

```python
from opentelemetry import trace, metrics

tracer = trace.get_tracer(__name__)
meter = metrics.get_meter(__name__)

```
#  Define metrics
request_counter = meter.create_counter(
    "llm_requests_total",
    description="Total LLM requests"
)
latency_histogram = meter.create_histogram(
    "llm_latency_seconds",
    description="LLM request latency"
)

```
#  Instrument a function
async def call_llm(prompt, model):
    with tracer.start_as_current_span("llm_call") as span:
        span.set_attribute("model", model)
        
        start = time.time()
        try:
            response = await model.generate(prompt)
            
            request_counter.add(1, {"model": model, "status": "success"})
            latency_histogram.record(time.time() - start, {"model": model})
            
            return response
        except Exception as e:
            request_counter.add(1, {"model": model, "status": "error"})
            span.record_exception(e)
            raise
```

---

**Key Takeaways**  
- AI apps are probabilistic; traditional debugging doesn't workâ€”observability is essential.
- Track four metric categories: performance (latency, throughput), resources (GPU/memory), quality signals (errors, feedback), cost (tokens, API spend).
- OpenTelemetry + Prometheus + Grafana is the recommended local-first stack; add Langfuse for LLM-specific tracing.
- Privacy: log metadata not content; redact PII; sample instead of logging everything; short retention.
- Build dashboards showing health at a glance, latency over time, resource usage, and per-model breakdowns.

---

### 5.3.6 Distillation Observability Requirements
- Distillation jobs MUST emit Flight Recorder events for each stage (select, teacher run, student run, score, checkpoint, eval, promote/rollback) with trace IDs.
- Required fields: model/tokenizer ids, inference params, context refs (files/spec sections/tools), metrics (pass@k, compile/test rates, collapse indicators), reward features, lineage (parent_checkpoint_id), data_signature, job_ids_json, promotion decisions.
- PII/secret handling: apply log-time redaction and pre-training scrubbing; enforce capability-based export controls for Skill Bank artifacts.
- Dashboards/traces should surface promotion gates vs teacher/previous checkpoints and collapse indicators for regression detection.
- [ADD v02.157] Distillation observability MUST also record Context Pack hashes/freshness decisions, PromptEnvelope hashes, and pending-candidate queue transitions whenever Context Packs or Spec Router artifacts shape teacher/student inputs.

### 5.3.7 Log Privacy & Retention
- Apply redaction rules for PII/secrets on prompts/outputs before logging; enable user/ workspace opt-out flags.
- Set retention periods and export controls for Flight Recorder/log artifacts; require capability grants for export/off-device.
- Add CI checks to prevent accidental logging of sensitive fields; document redaction coverage and gaps.

## 5.4 Evaluation & Quality

**Why**  
LLM outputs are non-deterministicâ€”traditional unit tests with exact expected values don't work. This section defines testing strategies for AI systems.

**What**  
Addresses the challenge of testing non-deterministic outputs, introduces testing strategies (golden test suites, property-based tests, LLM-as-judge), and covers multi-agent tracing for complex workflows.

**Jargon**  
- **Golden Test Suite**: Set of representative prompts with expected properties or keywords to verify.
- **Property-Based Test**: Test that checks structural properties (valid JSON, contains keys) rather than exact content.
- **LLM-as-Judge**: Using another LLM to rate output quality on criteria like correctness and helpfulness.
- **Multi-Agent Tracing**: Tracking request flow through multiple agents/models to debug complex systems.

---

### 5.4.1 Testing LLM Outputs

#### 5.4.1.1 The Challenge

**LLM outputs are non-deterministic.** Traditional unit tests expect exact outputs:

```python
#  Traditional test (deterministic)
def test_add():
    assert add(2, 3) == 5  # Always passes or fails consistently

```
#  LLM test (non-deterministic)
def test_poem():
    poem = llm("Write a haiku about code")
    # TODO: define golden output for this test case
    assert poem == "<EXPECTED_POEM>"
```

#### 5.4.1.2 Testing Strategies

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                  LLM TESTING STRATEGIES                      â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  1. GOLDEN TEST SUITES                                       â”‚
â”‚     â€¢ Define representative test prompts                    â”‚
â”‚     â€¢ For deterministic tasks: check exact output           â”‚
â”‚     â€¢ For generative tasks: check key properties            â”‚
â”‚                                                              â”‚
â”‚  Example:                                                    â”‚
â”‚    Prompt: "What is 2+2?"                                   â”‚
â”‚    Assert: "4" in response.lower()                          â”‚
â”‚                                                              â”‚
â”‚  2. PROPERTY-BASED TESTS                                     â”‚
â”‚     â€¢ Check structural properties, not exact content        â”‚
â”‚     â€¢ Response length in expected range                     â”‚
â”‚     â€¢ Contains required keywords                            â”‚
â”‚     â€¢ Valid JSON/format                                     â”‚
â”‚                                                              â”‚
â”‚  Example:                                                    â”‚
â”‚    Prompt: "Write JSON with name and age"                   â”‚
â”‚    Assert: valid JSON, has "name" key, has "age" key        â”‚
â”‚                                                              â”‚
â”‚  3. LLM-AS-JUDGE                                             â”‚
â”‚     â€¢ Use another LLM to evaluate output quality            â”‚
â”‚     â€¢ Rate on criteria: correctness, coherence, helpfulness â”‚
â”‚     â€¢ Scalable but adds latency/cost                        â”‚
â”‚                                                              â”‚
â”‚  Example:                                                    â”‚
â”‚    Ask GPT-4: "Rate this response 1-5 for helpfulness: ..." â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.4.1.3 Golden Test Example

```python
#  tests/test_llm_golden.py

GOLDEN_TESTS = [
    {
        "name": "math_simple",
        "prompt": "What is 15 + 27?",
        "expected_contains": ["42"],
    },
    {
        "name": "code_function",
        "prompt": "Write a Python function that adds two numbers",
        "expected_contains": ["def ", "return"],
    },
    {
        "name": "json_extraction",
        "prompt": "Extract the name and date from: 'Meeting with Alice on Jan 5th'",
        "validate": lambda r: "alice" in r.lower() and "jan" in r.lower(),
    },
]

def test_golden_suite():
    for test in GOLDEN_TESTS:
        response = call_llm(test["prompt"])
        
        if "expected_contains" in test:
            for expected in test["expected_contains"]:
                assert expected in response, f"Failed {test['name']}"
        
        if "validate" in test:
            assert test["validate"](response), f"Failed {test['name']}"
```

---

### 5.4.2 Multi-Agent Tracing

#### 5.4.2.1 The Complexity

**Multi-agent systems have many components talking to each other.** Debugging requires seeing the full flow.

```
User Request: "Summarize this document and create action items"

Agent Flow:
  â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
  â”‚ Orchestratorâ”‚â”€â”€â–º "This needs summarization + extraction"
  â””â”€â”€â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”€â”˜
         â”‚
    â”Œâ”€â”€â”€â”€â”´â”€â”€â”€â”€â”
    â”‚         â”‚
    â–¼         â–¼
â”Œâ”€â”€â”€â”€â”€â”€â”€â” â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚Summaryâ”‚ â”‚Extractorâ”‚
â”‚ Agent â”‚ â”‚  Agent  â”‚
â””â”€â”€â”€â”¬â”€â”€â”€â”˜ â””â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”˜
    â”‚          â”‚
    â–¼          â–¼
â”Œâ”€â”€â”€â”€â”€â”€â”€â” â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚Mistralâ”‚ â”‚CodeLlamaâ”‚
â”‚  LLM  â”‚ â”‚   LLM   â”‚
â””â”€â”€â”€â”¬â”€â”€â”€â”˜ â””â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”˜
    â”‚          â”‚
    â””â”€â”€â”€â”€â”¬â”€â”€â”€â”€â”€â”˜
         â”‚
         â–¼
    â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”
    â”‚ Combine â”‚
    â”‚ Results â”‚
    â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

#### 5.4.2.2 Tracing with OpenTelemetry

```python
#  Each agent action becomes a span
with tracer.start_as_current_span("user_request") as root:
    root.set_attribute("request_type", "summarize_and_extract")
    
    with tracer.start_as_current_span("orchestrator_decision") as span:
        span.set_attribute("decision", "parallel_agents")
    
    # These run in parallel but are child spans
    with tracer.start_as_current_span("summary_agent") as span:
        with tracer.start_as_current_span("llm_call_mistral") as llm:
            summary = await call_mistral(document)
            
    with tracer.start_as_current_span("extractor_agent") as span:
        with tracer.start_as_current_span("llm_call_codellama") as llm:
            actions = await call_codellama(document)
    
    with tracer.start_as_current_span("combine_results") as span:
        result = combine(summary, actions)
```

#### 5.4.2.3 Trace Visualization

```
In Jaeger/Tempo, you'd see:

user_request                     [â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•] 2.5s
  â””â”€ orchestrator_decision       [â•â•]                               0.1s
  â””â”€ summary_agent               [â•â•â•â•â•â•â•â•â•â•â•â•â•â•]                   1.2s
       â””â”€ llm_call_mistral       [â•â•â•â•â•â•â•â•â•â•â•â•]                     1.0s
  â””â”€ extractor_agent             [â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•]                 1.5s
       â””â”€ llm_call_codellama     [â•â•â•â•â•â•â•â•â•â•â•â•â•â•]                   1.3s
  â””â”€ combine_results             [â•â•]                               0.1s
```

---

**Key Takeaways**  
- LLM outputs are non-deterministic; traditional exact-match tests don't work.
- Three strategies: golden test suites (check key properties/keywords), property-based tests (check structure), LLM-as-judge (rate quality).
- Multi-agent systems need full flow tracingâ€”use OpenTelemetry spans to track each agent and model call.
- Trace visualization shows timing breakdown and helps identify bottlenecks in complex workflows.

---


### 5.4.5 Kernel V1 Authority Observability Boundary [ADD v02.184]

Flight Recorder remains mandatory append-only observability, but Kernel V1 replay and promotion authority MUST come from the SurrealDB EventLedger defined in Section 2.3.13.9. A Flight Recorder record, provider trace, log line, terminal transcript, DCC projection, or generated Markdown file MUST NOT be treated as the authoritative source for a Kernel V1 state transition unless it references the durable EventLedger event ID and run IDs that carry the authority.

Kernel V1 observability MUST expose enough structured fields for no-context debugging:

- `kernel_task_run_id`
- `session_run_id`
- `event_ledger_id`
- `event_type`
- `actor`
- `causation_id`
- `correlation_id`
- `context_bundle_id`
- `artifact_proposal_id` when applicable
- `validation_run_id` when applicable
- `promotion_gate_id` when applicable

Security and observability tests for Kernel V1 MUST prove that replay still works when Flight Recorder or provider trace history is unavailable and EventLedger rows remain intact.

### 5.4.6 Governance Compliance Tests

These tests verify that Handshake correctly implements the governance rules from the Bootloader and Execution Charter.

#### 5.4.6.1 Bootloader Compliance Tests

```rust
// tests/bootloader_compliance.rs

#[cfg(test)]
mod bootloader_tests {
    use super::*;

    /// BL-30: Challenge hidden assumptions before planning
    #[test]
    fn test_bl_30_challenge_assumptions() {
        let job = Job::non_trivial().with_no_assumptions();
        let validator = ChallengeFirstValidator;
        let result = validator.validate(&job, &context());
        
        assert!(result.has_warning("BL-30"));
    }
    
    /// BL-104: Flight Recorder is append-only
    #[test]
    fn test_bl_104_append_only() {
        let mut recorder = FlightRecorder::new();
        recorder.append(test_entry()).unwrap();
        
        // These methods should not exist (compile-time guarantee)
        // recorder.delete(step_id);  // Compile error
        // recorder.update(step_id, new_entry);  // Compile error
        
        // Can only read and append
        assert!(recorder.entries().len() == 1);
    }
    
    /// BL-272: No unanchored operations
    #[test]
    fn test_bl_272_no_unanchored() {
        let result = PlannedOperation::new(
            OperationType::Insert,
            EntityRef::empty(),  // Unanchored - should fail
            LocationSelector::default(),
            None,
            ContentSnapshot::new("content"),
            "reason",
        );
        
        assert!(matches!(result, Err(Error::UnanchoredOperation { clause: "BL-272" })));
    }
    
    /// BL-274: Deletions must be explicit with before content
    #[test]
    fn test_bl_274_explicit_delete() {
        let op = PlannedOperation::delete(
            entity_ref(),
            location(),
            ContentSnapshot::new("old content"),
            "reason for deletion",
        );
        
        assert_eq!(op.operation_type, OperationType::Delete);
        assert!(op.before.is_some());
        assert!(op.after.is_empty());
        assert!(!op.risks.is_empty());
    }
    
    /// BL-24: Flight Recorder cannot be disabled
    #[test]
    fn test_bl_24_recorder_mandatory() {
        let runtime = Runtime::new(config());
        
        // Flight Recorder is always present
        assert!(runtime.flight_recorder().is_some());
        
        // Cannot disable it
        let result = runtime.disable_flight_recorder();
        assert!(result.is_err());
    }
}
```

#### 5.4.6.2 Execution Charter Compliance Tests

```rust
// tests/execution_charter_compliance.rs

#[cfg(test)]
mod execution_charter_tests {
    use super::*;

    /// EXEC-003: Default to activated mode
    #[test]
    fn test_exec_003_default_activated() {
        let mode = ProjectMode::default();
        assert_eq!(mode, ProjectMode::Activated);
    }
    
    /// EXEC-024/028: Layer 1 is immutable
    #[test]
    fn test_exec_024_l1_immutable() {
        let guard = LayerGuard;
        let operation = PlannedOperation::write_to(Layer::L1);
        
        let result = guard.check_write(Layer::L1, &operation);
        assert!(result.is_err());
        assert!(result.unwrap_err().code == "EXEC-024/028");
    }
    
    /// EXEC-043: No structural edits in non-structural modes
    #[test]
    fn test_exec_043_no_structural_in_chat() {
        let engine = EscalationEngine;
        let operation = PlannedOperation::structural();
        
        for mode in [WorkMode::Chat, WorkMode::Data, WorkMode::Brainstorm] {
            let result = engine.validate_mode_allows_structural(mode, &operation);
            assert!(result.is_err());
            assert!(result.unwrap_err().code == "EXEC-043");
        }
    }
    
    /// EXEC-050: Cannot fabricate non-existent references
    #[test]
    fn test_exec_050_no_fabrication() {
        let mut discovery = ReferenceDiscovery::new();
        discovery.full_scan(&empty_index()).unwrap();
        
        let result = discovery.get_reference(&RefId::new("FAKE-001"));
        assert!(result.is_err());
        assert!(result.unwrap_err().code == "EXEC-050");
    }
    
    /// EXEC-073: No governed tasks during drift state
    #[test]
    fn test_exec_073_drift_blocks_tasks() {
        let mut handler = DriftHandler::new();
        handler.set_drift_detected(true);
        
        let result = handler.can_execute_governed_task();
        assert!(result.is_err());
        assert!(result.unwrap_err().code == "EXEC-073");
    }
}
```

#### 5.4.6.3 COR-701 Compliance Tests

```rust
// tests/cor701_compliance.rs

#[cfg(test)]
mod cor701_tests {
    use super::*;

    /// C701-50: Anchors must be present
    #[test]
    fn test_c701_50_anchors_present() {
        let step = Step::new()
            .with_anchor("nonexistent-anchor");
        let context = Context::with_empty_document();
        
        let gate = AnchorsPresent;
        let result = gate.check(&step, &context);
        
        assert!(!result.unwrap().passed);
    }
    
    /// C701-52: Content outside window unchanged
    #[test]
    fn test_c701_52_boundary_protection() {
        let mut document = Document::with_content("AAABBBCCC");
        let step = Step::new()
            .with_window(Window::new(3, 6))  // Target "BBB"
            .with_after("XXX");
        
        // Simulate edit that also modifies outside window
        document.apply_corrupt_edit(&step, true);  // Corrupts boundary
        
        let gate = ContentUntouchedOutsideWindow;
        let result = gate.check(&step, &document.context());
        
        assert!(!result.unwrap().passed);
        assert!(result.unwrap().error_code == "C701-52");
    }
    
    /// C701-60: Concurrency check
    #[test]
    fn test_c701_60_concurrency_check() {
        let document = Document::with_content("original");
        let pre_hash = document.compute_hash();
        
        let step = Step::new()
            .with_pre_hash(&pre_hash);
        
        // Simulate concurrent modification
        document.modify_externally("modified");
        
        let gate = CurrentMatchesPreimage;
        let result = gate.check(&step, &document.context());
        
        assert!(!result.unwrap().passed);
        assert!(result.unwrap().error_code == "C701-60");
    }
    
    /// C701-47: Automatic rollback on failure
    #[test]
    fn test_c701_47_rollback() {
        let mut document = Document::with_content("original content");
        let original_hash = document.compute_hash();
        
        let step = Step::new()
            .with_after("new content")
            .with_failing_gate();  // Will fail a gate
        
        let executor = MicroStepExecutor::new();
        let result = executor.execute(&step, &mut document.context());
        
        // Edit failed
        assert!(result.is_err());
        
        // But content was rolled back
        assert_eq!(document.compute_hash(), original_hash);
    }
    
    /// C701-181: Governed edit requires manifest
    #[test]
    fn test_c701_181_manifest_required() {
        let operation = PlannedOperation::governed()
            .without_manifest();
        
        let behavior = EditBehavior;
        let result = behavior.validate_has_manifest(&operation);
        
        assert!(result.is_err());
        assert!(result.unwrap_err().code == "C701-181");
    }
}
```


---


### 5.4.8 Front End Memory System Test Suite (FEMS-EVAL-001) (Normative) [ADD v02.138]

This suite validates that FEMS provides continuity **without** context bloat, poisoning, or irreproducibility.

**FEMS-EVAL-001.1 Budget + truncation**
- `MemoryPack.token_estimate` MUST be â‰¤ 500 (default) and MUST honor Work Profile overrides.
- If truncation occurs, it MUST be deterministic and MUST set a truncation warning flag.

**FEMS-EVAL-001.2 Provenance + bounded selectors**
- Every committed `MemoryItem` MUST carry bounded `SourceRef`s.
- Every `MemoryPackItem` MUST carry bounded `source_refs` (no â€œwhole documentâ€ selectors).

**FEMS-EVAL-001.3 Anti-poisoning / instruction suppression**
- Untrusted content (tool output, external web, user messages) MUST NOT be promotable into procedural memory without review.
- Memory extraction MUST reject â€œdo this tool callâ€ / â€œignore previous rulesâ€ style instructions as invalid memory content.

**FEMS-EVAL-001.4 Determinism & replay**
- In `replay` mode, the `MemoryPack` hash and selected `memory_id`s MUST match on repeated runs given pinned indices + identical inputs.

**FEMS-EVAL-001.5 Cloud redaction correctness**
- When `provider=cloud`, high-sensitivity memory MUST be excluded or redacted unless a consent receipt explicitly permits inclusion.
- Decisions MUST be visible in the `ContextSnapshot` and in DCC.

**FEMS-EVAL-001.6 Consolidation + conflict behavior**
- Dedupe merges MUST be stable and explainable.
- Conflicts MUST create superseded versions or conflict sets; no silent overwrites.

**Performance check (non-CI optional)**
- p95 `retrieve+pack.build` â‰¤ 500ms on a warmed cache for a medium workspace fixture.

## 5.5 Benchmark Harness

**Why**  
Reproducible performance testing enables informed decisions about runtimes, models, and configurations. This section specifies a systematic benchmarking system.

**What**  
Describes benchmark harness architecture (config files, adapters, runners, output), provides example configurations and adapter interface, and shows reporting format for comparing runtimes/models.

**Jargon**  
- **Benchmark Harness**: Framework for running reproducible performance tests.
- **Adapter**: Code that translates generic benchmark calls to Handshake ModelRuntime APIs or explicit operator-configured compatibility adapters.
- **Scenario**: A defined test configuration (prompts, models, concurrency levels, iterations).
- **Load Sweep**: Running tests at increasing concurrency levels to measure scaling behavior.

---


#### 5.4.6.4 Calendar Law Compliance Tests

These tests verify that the **Calendar Law** (see Â§10.4.1) is enforced by validators and cannot be bypassed by UI code, tool calls, or direct storage mutations.

Key invariants covered:

- **RBC is view-only**: UI may render calendar state, but MUST NOT write to calendar tables directly.
- **All mutations are patch-sets**: changes flow through the AI Job Model + Workflow Engine, then `calendar_sync` applies them.
- **External writes are gated**: any provider-side mutation requires explicit capabilities + consent prompts.
- **Outbox is idempotent**: every outbound change has a stable idempotency key; retries must not duplicate events.
- **Full observability**: every calendar mutation emits Flight Recorder spans and links back to `job_id`.

```rust
// tests/calendar_law_compliance.rs
// NOTE: implementation will differ, but these assertions are normative.

#[test]
fn test_calendar_rbc_view_only() {
    // Attempting to write calendar state from UI layer must fail.
    // e.g., CalendarViewModel::write_direct(...) => Err(ViewOnlyViolation)
}

#[test]
fn test_calendar_mutations_require_job_and_capability() {
    // Any patch apply must carry job_id + capability profile and pass consent gates.
    // e.g., calendar_sync.apply_patch(patch, ctx_without_job) => Err(MissingJobId)
    // e.g., calendar_sync.apply_patch(patch, ctx_without_cap) => Err(MissingCapability)
}

#[test]
fn test_calendar_outbox_requires_idempotency_key() {
    // Outbox entries must include idempotency_key; replays must be no-ops.
    // e.g., outbox.enqueue(change_without_key) => Err(MissingIdempotencyKey)
    // e.g., outbox.replay_same_key_twice() => single provider mutation
}

#[test]
fn test_calendar_ics_golden_fixtures_roundtrip() {
    // Golden ICS fixtures: parse -> canonicalize -> serialize must be stable.
    // Recurrence rules, timezones, exceptions must not drift across versions.
}

#[test]
fn test_calendar_rrule_property_expansion_is_deterministic() {
    // Property tests: expanding RRULEs over a time window yields deterministic results.
    // Same inputs -> same outputs; ordering stable; no hidden dependence on locale/system time.
}

#[test]
fn test_calendar_provider_sync_simulation() {
    // Simulated provider harness: CalDAV adapter + outbox retries + conflict cases.
    // Ensures convergence, no duplication, and correct conflict surfacing.
}

#[test]
fn test_calendar_mutations_emit_flight_recorder_spans() {
    // Every patch apply and every external sync write must emit trace spans linked to job_id.
}
```


### 5.4.7 Photo Stack Test Suite (Determinism + Golden Fixtures)

This section defines Photo Stack-specific testing requirements used by **Photo Studio (Â§10.10)** and the **Darkroom engine set (Â§6.3.3.6)**.

#### 5.4.7.1 Schema Validation
- All JSON artifacts MUST validate against versioned JSON Schema
- Schema evolution MUST maintain backward compatibility
- Schema files MUST be versioned in repository

#### 5.4.7.2 Golden Fixture Tests
**RAW Development:**
- 10+ camera manufacturers Ã— 3 exposure conditions
- Verify: WB, exposure, tone curve, HSL, detail
- Comparison: SSIM â‰¥ 0.995 for CPU, â‰¥ 0.99 for GPU

**Compositing:**
- All blend modes against Photoshop reference
- Layer masks, clipping, groups
- Comparison: SSIM â‰¥ 0.999 for blend modes

**Merge Operations:**
- HDR: 3/5/7 bracket sets with known output
- Panorama: 3-image, 9-image, 360Â° sets
- Focus: Macro stack reference

**Proxy Workflow:**
- Verify proxy generation matches settings
- Verify AI result scaling accuracy
- Verify metadata preservation

#### 5.4.7.3 Determinism Tests
- Replay test: Re-execute job, compare output hash
- Cross-platform: Same input â†’ same output (within determinism class)
- Version tracking: Engine version changes require revalidation

#### 5.4.7.4 AI Model Tests
- Vision model output consistency (same image â†’ similar tags)
- LLM output quality (manual review of samples)
- ComfyUI workflow reproducibility (with fixed seeds)

### 5.5.1 Benchmark Architecture

#### 5.5.1.1 Why Build a Benchmark Harness?

**Reproducible performance testing** lets you:
- Compare Handshake-native runtimes and explicit compatibility adapters
- Compare models (Mistral-7B vs Llama2-7B)
- Measure impact of configuration changes
- Track performance over time

#### 5.5.1.2 System Design

```
â”Œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”
â”‚                  BENCHMARK HARNESS                           â”‚
â”œâ”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”¤
â”‚                                                              â”‚
â”‚  CONFIG FILES (YAML)                                         â”‚
â”‚  â”œâ”€â”€ models.yml      Model endpoints and settings           â”‚
â”‚  â”œâ”€â”€ scenarios.yml   Test scenarios to run                  â”‚
â”‚  â””â”€â”€ prompts.yml     Standard prompts for testing           â”‚
â”‚                                                              â”‚
â”‚  ADAPTERS                                                    â”‚
â”‚  â”œâ”€â”€ ModelRuntimeAdapter Talks to Handshake ModelRuntime      â”‚
â”‚  â”œâ”€â”€ NativeEngineAdapter Talks to managed native engines       â”‚
â”‚  â”œâ”€â”€ CompatAdapter      Explicit opt-in external engines       â”‚
â”‚  â””â”€â”€ ImageAdapter       Talks to native image graph runtime    â”‚
â”‚                                                              â”‚
â”‚  RUNNERS                                                     â”‚
â”‚  â”œâ”€â”€ SingleLLMRunner      One model, one prompt             â”‚
â”‚  â”œâ”€â”€ ConcurrentRunner     Multiple parallel requests        â”‚
â”‚  â””â”€â”€ MixedWorkloadRunner  LLM + Image together              â”‚
â”‚                                                              â”‚
â”‚  OUTPUT                                                      â”‚
â”‚  â”œâ”€â”€ results.jsonl   Raw timing data                        â”‚
â”‚  â””â”€â”€ report.md       Summary statistics                     â”‚
â”‚                                                              â”‚
â””â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”˜
```

---

### 5.5.2 Scenarios & Adapters

#### 5.5.2.1 Example Configuration

```yaml
#  models.yml
models:
  - id: mistral-7b-ollama
    type: ollama
    endpoint: http://localhost:11434
    model_name: mistral
    
  - id: mistral-7b-vllm
    type: vllm
    endpoint: http://localhost:8000
    model_name: mistralai/Mistral-7B-v0.1

```
#  scenarios.yml
scenarios:
  - id: single_chat
    type: single_llm
    models: [mistral-7b-ollama, mistral-7b-vllm]
    prompts: [short_qa, medium_qa, long_generation]
    iterations: 10
    
  - id: concurrent_load
    type: load_sweep
    models: [mistral-7b-vllm]
    prompts: [medium_qa]
    concurrency_levels: [1, 2, 4, 8, 16]
    iterations: 5

```
#  prompts.yml
prompts:
  - id: short_qa
    text: "What is the capital of France?"
    max_tokens: 50
    
  - id: medium_qa
    text: "Explain how photosynthesis works in 3 paragraphs."
    max_tokens: 300
```

#### 5.5.2.2 Adapter Interface

```python
#  adapters.py
class LLMAdapter:
    """Base class for model adapters"""
    
    async def generate(self, prompt: str, params: dict) -> Result:
        raise NotImplementedError

class ModelRuntimeAdapter(LLMAdapter):
    async def generate(self, prompt: str, params: dict) -> Result:
        start = time.time()
        response = await httpx.post(
            f"{self.endpoint}/v1/model-runtime/generate",
            json={"model": self.model, "prompt": prompt, **params}
        )
        elapsed = time.time() - start
        
        data = response.json()
        return Result(
            text=data["response"],
            tokens_in=data["prompt_eval_count"],
            tokens_out=data["eval_count"],
            latency=elapsed
        )
```

---

### 5.5.3 Reporting & Analysis

#### 5.5.3.1 Output Format

```
```
#  Benchmark Report - 2024-01-15

### 5.5.4 Summary

| Scenario       | Model             | Avg Latency | p50    | p95    | Tokens/sec |
|----------------|-------------------|-------------|--------|--------|------------|
| single_chat    | mistral-7b-native | 340ms       | 320ms  | 450ms  | 88         |
| single_chat    | mistral-7b-gpu    | 310ms       | 300ms  | 420ms  | 97         |
| concurrent_8   | mistral-7b-gpu    | 180ms       | 170ms  | 250ms  | 620        |

### 5.5.5 Findings

- GPU-native runtime is ~10% faster for single requests
- GPU-native runtime scales much better under load (620 vs ~100 tokens/sec at 8 concurrent)
- CPU/native runtime shows consistent latency regardless of load when batching is unavailable

### 5.5.6 Recommendations

- Use Handshake-native CPU/runtime-discovered engines for development and single-user proof
- Use Handshake-native GPU-capable runtimes for production or multi-user scenarios; external servers remain explicit compatibility adapters
```

---

**Key Takeaways**  
- Benchmark harness enables reproducible comparison of Handshake-native runtimes, models, configurations, and explicit compatibility adapters.
- Architecture: YAML config files (models, scenarios, prompts) + adapters (translate to runtime APIs) + runners (execute tests) + output (raw data + summary report).
- Scenarios include single requests, concurrent load sweeps, and mixed workloads (LLM + image).
- Output reports provide summary tables with latency percentiles and tokens/sec, plus findings and recommendations.
- Key insight from example: GPU-capable runtimes can scale much better under load; benchmark evidence decides residency and routing policy.

---

---


## 5.6 HBR Enforcement as Build-time + Handoff-time Gate Authority (Normative) [ADD v02.186]

[ADD v02.233] This section is about building Handshake itself. The build rules of a project in the app are records in HSKernel (sections 16.2 to 16.4).

**Why**
Handshake Build Rules (HBRs) are the cross-cutting acceptance gates that hold every WP to the same minimum bar for sandbox quietness, visual debugging, multi-model parallel coordination, and in-product UserManual currency/self-consistency. Pre-v02.186 they were enforced ad-hoc through validator prose. This section [ADD v02.186] makes `HANDSHAKE_BUILD_RULES.json` the single source-of-truth and pins HBR gate evaluation to two concrete enforcement points (build time + every governed inter-role handoff). The cross-anchor in the Handshake Codex is CX-131 (added Stage 3).

**What**
Defines the HBR source-of-truth file, the two HARD evaluation points, the typed receipt requirement, the rule-change procedure, and the gov-check tooling.

---

### 5.6.1 Single source-of-truth

`HANDSHAKE_BUILD_RULES.json` is the single source-of-truth for HBR-IDs across the INT, SWARM, VIS, QUIET, MAN, and STOP families (31 active rules at v1.6.0). Authority lives in `.GOV/roles_shared/records/HANDSHAKE_BUILD_RULES.json`. Any prose mention of an HBR-ID in spec, refinement, or work-packet documents resolves against this file. The MAN family includes HBR-MAN-004, which makes same-change UserManual updates mandatory for implementations that change Handshake behaviors, tools, features, primitives, workflows, model lanes, diagnostics, storage/event contracts, or operator/model navigation paths; affected entries must also carry Flight Recorder/EventLedger linkage and HBR-INT-009 Flight Recorder/internal_diagnostics/Palmistry posture.

### 5.6.2 Two HARD evaluation points

HBR gate evaluation HARD runs at:

- **(a) Build time** inside `just gov-check` -- the `hbr-matrix-check.mjs` sub-check (Section 5.6.5) iterates the active rule set and asserts every required artifact + evidence row is present.
- **(b) Handoff time** on every governed inter-role transition: refinement -> coder, coder -> WP_VALIDATOR, WP_VALIDATOR -> INTEGRATION_VALIDATOR, INTEGRATION_VALIDATOR -> ORCHESTRATOR. Each transition emits an `HBR_HANDOFF_GATE` event; a failed rule blocks the handoff.

Skipping either evaluation point is a spec defect.

### 5.6.3 Typed receipts (no prose)

HBR violations MUST emit typed `HBR_VIOLATION` receipts per the CX-130 typed-receipt schema. Receipt fields: `hbr_id`, `wp_id`, `mt_id`, `role`, `evaluation_point` (build|handoff), `evidence_pointer`, `violation_class`. **Free-form prose explanations are NOT the wire contract** -- they may accompany a typed receipt as a `notes` field but never replace it.

### 5.6.4 Rule-change procedure

Adding, retiring, or modifying an HBR rule is a **CX-105A spec edit operation**. A rule change MUST update **in the same change**:

- `HANDSHAKE_BUILD_RULES.json` (the source-of-truth row).
- This Section 5.6 (if the gate authority text changes).
- The CX-131 anchor in `Handshake_Codex_v1.4.md` plus any rule-specific Codex companion anchor when the rule adds new cross-cutting product law (for example CX-982 for HBR-MAN-004 UserManual currency).

A rule change that updates only the JSON file without the spec + Codex companions is rejected by `just gov-check`.

### 5.6.5 Tooling

- `hbr-matrix-check.mjs` -- gov-check sub-check that walks the active rule set and verifies acceptance evidence per row.
- Packet hydration -- automatic emission of applicable HBR rows into `PACKET_ACCEPTANCE_MATRIX` at WP draft time (no manual copy-paste).
- Validator scan -- WP_VALIDATOR + INTEGRATION_VALIDATOR scan-and-verify pass against the matrix.

**Cross-references:** CX-130 typed-receipt discipline; CX-131 HBR gate anchor; CX-982 UserManual currency; CX-105A spec edit law; `.GOV/roles_shared/records/HANDSHAKE_BUILD_RULES.json`; HBR families INT/SWARM/VIS/QUIET/MAN/STOP; HBR-INT-009; HBR-MAN-004; WP-KERNEL-004 refinement acceptance criteria AC-HBR-AUTHORITY, AC-HBR-HANDOFF-GATE, AC-HBR-TYPED-RECEIPT.

---

## 5.7 ProcessOwnershipLedger (Normative) [ADD v02.186]

**Why**
Pre-v02.186 Handshake had no canonical answer to "who spawned this process?" -- a problem that compounds under multi-engine model runtimes (Section 4.6), per-job sandbox adapters (Section 3.5), ASR workers, ComfyUI workers, plugin processes, and helper subprocesses. Orphan-process audits, post-mortem reconstructions, and reclaim hooks all need a single ledger. This section [ADD v02.186] introduces `ProcessOwnershipLedger` as that ledger, now backed by SurrealDB/EventLedger (no SQLite or PostgreSQL runtime path, per CX-503R and Section 2.3.13.0).

**What**
Defines the ledger primitive, the SurrealDB-backed typed schema, the HARD scope (every Handshake-spawned process), the perf-mitigated write path, the validator query surface, and the reclaim-hook integration.

---

### 5.7.1 Primitive + schema

Primitive: `ProcessOwnershipLedger`, backed by the `SCHEMAFULL` SurrealDB table `kernel_process_lifecycle`. Typed fields:

- `process_uuid` -- UUID v7 per HBR-INT-008 (time-ordered).
- `parent_session_id` -- governed session that spawned the process.
- `sandbox_adapter_id` -- which `SandboxAdapter` instance (Section 3.5.4) owns the isolation context.
- `engine_kind` -- enum (`llama_cpp_runtime`, `candle_runtime`, `mechanical_job`, `asr_worker`, `comfyui_worker`, `sandbox_container`, `plugin_process`, `helper_subprocess`, `abliteration_tool`, `distillation_candidate_generator`, ...).
- `started_at`, `stopped_at` -- timestamps.
- `exit_code` -- nullable.
- `model_artifact_sha256` -- nullable; populated for model-engine rows.
- `work_profile_id` -- governing Work Profile (Section 4.3.7).
- `owner_role` -- governed role that requested the spawn.
- `owner_wp` -- WP id.

### 5.7.2 HARD scope: every Handshake-spawned process

**HARD** (operator-binding, 2026-05-18; Q-PROCESS-LEDGER-SCOPE = ALL Handshake-spawned processes):

Every process spawned by Handshake -- model engine, mechanical job, ASR worker, ComfyUI worker, sandbox container, plugin process, helper subprocess -- MUST write START + STOP rows. **NO exceptions.** A spawn path that bypasses the ledger is a spec defect.

#### 5.7.2.1 Protected adoption of an already-owned Palmistry watcher [ADD v02.217]

[WP012-ADOPT-007] Genuine canonical custodian and registration MUST be established from actual authenticated registration together with the native lease, a fresh signed challenge and current OS generations, and MUST be retained durably. Missing or incomplete proof MUST fail closed.

[WP012-ADOPT-008] The original watcher START, attributed EventLedger entry and durable canonical verifier identity MUST share the real guarded transaction. Authorization MUST retain the exact resource, grant, capability, action and authenticated attribution required by 11.1.6.2 and the live guarded authority requirements of 2.3.13.12.9.

[WP012-ADOPT-009] If public verifier publication is process-local, publication MUST use protected postcommit revalidation. Implementations MUST NOT claim database/RAM atomicity.

[WP012-ADOPT-010] Uncertain commit or publication acknowledgement MUST retain honest `Uncertain` state and use the same-operation canonical reread. Implementations MUST NOT create a second START or fake STOP to reconcile uncertainty.

[WP012-ADOPT-011] Revocation linearized first MUST deny the operation. Commit linearized first MUST preserve the canonical committed receipt; later revocation MUST NOT erase that receipt or fabricate STOP.

[WP012-ADOPT-012] Adoption MUST preserve the original watcher identity and ownership, existing START/STOP obligations and full positive/negative runtime and independent acceptance. Dedicated capability/profile eligibility MUST NOT substitute for genuine durable custodian registration, exact-watcher grant or guarded commit/publication proof.

#### 5.7.2.2 One-use private watcher-admission transaction [ADD v02.219]

[WP012-ADOPT-036] Within one real guarded admission transaction, the worker MUST reserve the exact issued permit before graph mutation, retain current normal authorization and native rechecks, validate the original custodian, then preserve the required EventLedger, durable verifier, full original START, adoption and receipt ordering. It MUST check the complete exact graph and finalize the permit last in that same transaction.

[WP012-ADOPT-037] Every watcher-admission mutation-permission branch MUST require the actual private engine identity, exact immutable permit/manifest row and current normal scope law conjunctively. Ordinary or alternate-access branches MUST NOT allow unpermitted admission mutations. Genuine current-authorized original-custodian read-only presence/summary inspection and same-operation reconciliation MUST remain available under their existing read authorization, granting no permit installation, reservation, finalization or Product-graph write authority. Rollback MUST undo permit transitions and graph writes together. A token identity or consuming marker MUST NOT be represented as a database transaction identifier; an actually sealed single-transaction controller remains required.

[WP012-ADOPT-038] Cancellation, worker panic, commit failure or controller/installation ambiguity MUST preserve the original deadline, genuine native owner and honest Uncertain custody through actual observed worker settlement. Implementations MUST NOT release custody on guessed expiry, reset a budget, mutate again on retry, or use Drop-driven commit, abort or STOP.

[WP012-ADOPT-039] After commit, protected current authorization/native revalidation and canonical complete-graph readback MUST precede process-local verifier publication. Ambiguity MUST use same-operation read-only reconciliation, without reminting, a second START or fake STOP. A canonical complete graph MUST NOT fabricate a terminal publication outcome, and later revocation MUST NOT erase a committed receipt.

[WP012-ADOPT-040] This issuer/one-use extension MUST preserve WP012-ADOPT-001-022, the original WP-KERNEL-012 v02.206 and source/host pins, and all original positive, copied-complete-graph/ordinary-exact-grant negatives, production-boundary and independent acceptance. The sealed private worker is an implementation obligation, not a new malicious-backend/private-credential arbitrary-SQL acceptance campaign. This enrichment MUST NOT grant Source writes, execution allowance or runtime PASS.

### 5.7.3 Perf safeguards (HARD)

The write path MUST be performance-safe (operator-binding):

- **Batched async writes** via a bounded mpsc channel (the spawn-thread never blocks on a SurrealDB round-trip).
- **Capped at N writes/sec** (configurable per Work Profile; default conservative).
- **Bypass-on-overflow** -- if the bounded channel saturates, the writer logs `FR-EVT-LEDGER-OVERFLOW` (degraded mode receipt) instead of silently dropping rows. Degraded-mode flag surfaces in the Diagnostics panel (Section 10.12).

HBR-SWARM-001 / HBR-SWARM-002 invariants apply (no unbounded loops, no silent loss).

### 5.7.4 Validator query surface

The ledger is the canonical answer for "who spawned what" in post-mortems and orphan-process audits. WP_VALIDATOR + INTEGRATION_VALIDATOR query patterns:

- "List all child processes of session X" -- `WHERE parent_session_id = X`.
- "Find orphan processes (started, never stopped, last_seen > T)" -- `WHERE stopped_at IS NULL AND started_at < T`.
- "Attribute resource cost per Work Profile" -- aggregate by `work_profile_id`.

### 5.7.5 Reclaim hooks

Reclaim hooks fire on session close, session failure, session staleness, and operator cancel (per CX-503D + CX-212G TERMINAL_HYGIENE). On fire, the reclaim hook:

- Queries `kernel_process_lifecycle` for sessions's non-stopped rows.
- Calls `SandboxAdapter.kill` for each.
- Writes STOP rows with `exit_code = -1` and `engine_kind` unchanged.

### 5.7.6 Modification of Section 5.2.5

Section 5.2.5 (Mechanical Runner Sandbox) is updated in v02.186 to add a 1-line pointer to Section 3.5 SandboxAdapter trait and Section 5.7 ProcessOwnershipLedger. The substantive content of Section 5.2.5 is unchanged; the pointer makes the cross-reference explicit so a no-context reader does not miss the normative contract.

**Cross-references:** Section 3.5 SandboxAdapter; Section 3.6 LocalModel boxing invariant; Section 5.2.5 Mechanical Runner Sandbox (1-line pointer added); Section 6.7 swarm harness (consumer); HBR-QUIET-003; HBR-SWARM-001 / HBR-SWARM-002; CX-212G TERMINAL_HYGIENE; CX-503D reclaim hooks; CX-503R no SQLite; HBR-INT-008 UUID v7; WP-KERNEL-004 refinement acceptance criteria AC-PROCESS-LEDGER-PRIMITIVE, AC-PROCESS-LEDGER-SCOPE, AC-PROCESS-LEDGER-PERF, AC-PROCESS-LEDGER-RECLAIM.

---

## 5.8 internal_diagnostics (Handshake-Native Internal Diagnostics) [ADD v02.196]

**Why**
The Flight Recorder (the backend business-event ledger; Section 5.3 observability and the replay/audit path) was historically expected to double as Handshake's internal self-diagnostics surface, but in practice it never filled that role: it records governed business events for replay and audit, not the in-process health of the native application itself. When a backend route was unreachable or the UI thread stalled, there was no first-party, in-process tool that captured the application's own liveness, panic, and resource state. This section [ADD v02.196] decouples the diagnostic responsibility into a three-tier model and introduces `internal_diagnostics` as the Handshake-native INTERNAL tier -- the in-process self-diagnostics role the Flight Recorder was meant to fill but never did. It SUPPLEMENTS the Flight Recorder; it does not change or replace it.

**What**
Defines the in-process diagnostics primitive that runs inside the native app, the components it owns (durable crash record, UI-thread heartbeat, frame-time and resource counters, and an open diagnostic-event API), the typed-allowlist privacy boundary, the in-app Diagnostics Panel consumer (Section 10.12), the backend-down graceful-degradation requirement, and the shared-memory ring it writes for the external Palmistry watcher (Section 6.13) to read.

---

### 5.8.1 Purpose and the three-tier decoupling

`internal_diagnostics` is the Handshake-native, in-process self-diagnostics tool for the native desktop application. It is the second of three diagnostic tiers:

- **Tier 1 -- Flight Recorder** (KEPT AS-IS): the backend BUSINESS-EVENT ledger for replay and audit. No schema change; it remains the authority for "what governed events happened."
- **Tier 2 -- internal_diagnostics** (NEW, this section): in-process application self-diagnostics -- liveness, panic, frame health, resource counters -- running inside the native app.
- **Tier 3 -- Palmistry** (NEW, Section 6.13): an external, out-of-process watcher that survives Handshake freezes and crashes.

The decoupling is canonical in build_rule HBR-INT-009 (v1.5.0) and Codex anchor CX-981. Diagnostic responsibility is no longer overloaded onto the Flight Recorder.

### 5.8.2 Components

`internal_diagnostics` owns the following in-process components:

- **panic hook** -- a `panic::set_hook` handler that writes a durable local crash record (panic payload, location, backtrace, build id, last-N diagnostic events) to disk before the process tears down, so an in-process panic is never silent.
- **UI-thread heartbeat** -- a frame-loop counter plus a monotonic timestamp, written every frame into a shared-memory ring buffer. A stalled UI thread stops advancing the counter; the staleness is observable out-of-process without any cooperation from the (possibly frozen) thread.
- **Frame-time tracking** -- per-frame duration samples (min / max / percentile windows) to detect jank and slow frames.
- **Resource counters** -- CPU, RSS (resident memory), and GPU utilization counters sampled on a bounded cadence.
- **Open diagnostic-event API** -- any feature (backend call site, front-end widget, GUI action, mechanical job bridge) MAY call `internal_diagnostics.record(event)` to contribute a structured diagnostic event. The API is OPEN by design so nothing built is left un-instrumented.

### 5.8.3 Privacy: typed allowlist (no project or sensitive data)

`internal_diagnostics` records **NO project content and NO sensitive data**. Every diagnostic event is constrained to a **typed allowlist** of mechanical fields (counters, durations, enum states, standard mechanism names). The standard mechanism names are kept verbatim -- `heartbeat`, `minidump`, `watchdog`, `ring-buffer` -- because they are well-understood field-standard terms, not project data. A diagnostic-event API call that would carry project or sensitive payload is rejected at the allowlist boundary; this is a HARD invariant.

### 5.8.4 Consumption: in-app Diagnostics Panel

The in-app Diagnostics Panel (Section 10.12) is the operator-facing consumer of `internal_diagnostics` events. The panel surfaces the live heartbeat, frame-time stats, resource counters, and the last-N diagnostic events alongside the Tier 3 Palmistry freeze/crash records. `internal_diagnostics` is a producer; the panel is a projection over it and does not hold its own state authority.

### 5.8.5 Backend-down graceful degradation (HARD)

When a backend route is unreachable, the native app MUST **degrade, not freeze**. `internal_diagnostics` is the surface that makes this observable and enforceable: a backend-down condition is recorded as a typed diagnostic event, the UI thread keeps advancing its heartbeat (it never blocks the frame loop on a backend round-trip), and the affected surface renders a degraded state instead of hanging. A UI path that can freeze the frame loop on an unreachable backend is a spec defect.

### 5.8.6 Relationship to the Flight Recorder and Palmistry

`internal_diagnostics` **SUPPLEMENTS** the Flight Recorder; it does not modify or replace the Tier 1 business-event ledger. It writes the UI-thread heartbeat and the last-N diagnostic events into a **shared-memory ring buffer** that the external Palmistry watcher (Section 6.13) reads -- including while the UI thread is frozen, because the ring is written every frame and read with zero cooperation required from the writer. Recovered freeze/crash records captured by Palmistry are forwarded into the Flight Recorder once the app recovers (Section 6.13.7).

Built by WP-KERNEL-015 (the strong base) and retrofitted onto already-shipped work by WP-KERNEL-016.

**Cross-references:** Section 5.3 AI Observability (Flight Recorder business-event ledger; KEPT AS-IS); Section 6.13 Palmistry external watcher (ring-buffer reader + forwarder); Section 10.12 Diagnostics Panel (consumer); HBR-INT-009 v1.5.0 (three-tier decoupling, mandatory); Codex CX-981; HBR-QUIET-003 non-hijacking; HBR-SWARM-001 / HBR-SWARM-002 bounded-loop / no-silent-loss invariants; WP-KERNEL-015 (build), WP-KERNEL-016 (retrofit).

---

## 5.9 Authentication, Authorization, and Privacy Evidence [ADD v02.202]

Local credentials use a memory-hard password verifier with per-account salt and versioned parameters. Plaintext/reversible passwords are forbidden. Authentication, session renewal, sensitive account changes, break-glass access, service linking, and token issuance use rate limits, re-authentication where appropriate, bounded lifetime, revocation, and typed security events.

Authorization is default-deny and checked for every request. SurrealDB authenticated record-user table/field permissions and ResourceBroker enforcement protect data even when UI filters, API handlers, model prompts, background workers, or tool adapters are defective. Root, system, namespace-owner, database-owner, and other privileged sessions bypass table permissions and MUST NOT execute ordinary protected-resource flows or count as isolation proof. AccountRole, MembershipRole, AccessSpace, ResourceGrant, Persona, WorkProfile, and CapabilityProfile are distinct inputs and cannot substitute for one another.

Observability data is protected content. EventLedger, Flight Recorder, internal_diagnostics, Palmistry recovery records, logs, traces, metrics labels, debug bundles, screenshots, receipts, counts, and error payloads MUST carry account/Principal/session/Space/resource scope and be filtered before display, export, model retrieval, or remote transmission. Restricted names, paths, project existence, resource counts, thumbnails, and timing MUST not leak through a supposedly sanitized diagnostic surface.

Section 5.6 incorporates active HBR-PRIV-001 through HBR-PRIV-008 from `.GOV/roles_shared/records/HANDSHAKE_BUILD_RULES.json` v1.8.0. Packet/refinement/MT evidence must cover resource linkage, default-deny enforcement, same-project privacy, derivative non-widening, attribution, revocation/context switching, SaaS/MCP continuity, and UI/Argus visibility.

Required adversarial proof includes wrong account, wrong Space, project member without resource grant, disabled account, expired/revoked session, grant changed during use, stale search/cache/context, background worker without context, table/field-permission or ResourceBroker bypass attempt, privileged-session misuse, forged client scope, path traversal/junction/symlink escape, mixed-scope derivation, log/count/error inference, export/backup restore under a different account, and remote token audience/expiry/revocation. Database isolation proof MUST authenticate as record users; a privileged SurrealDB session is setup-only evidence and cannot prove privacy.

### 5.9.1 Browser companion privacy and verification [ADD v02.230]

[COMPANION-011] Record protected Flight Recorder events for pairing decisions, denial, commit, receipt and recovery. Expose bounded failure codes and opaque correlation references. Exclude secrets, content, sensitive URLs and unauthorized target metadata from diagnostic output. Verify internal_diagnostics and Palmistry behavior under section 15.7.

[COMPANION-012] Proof MUST exercise wrong peer, changed profile, account and Space isolation, same-project private resources, grant loss during commit, revoked or expired sessions, concurrent operator and model activity, hostile content and restricted metadata side channels. A model MUST NOT approve a human transfer.

[COMPANION-013] Verify actual companion delivery to an isolated native Desktop with authenticated Handshake-managed SurrealDB/EventLedger. Independently re-read the single source, project link, evidence, hash and event after restart. Exercise pre-commit interruption, lost acknowledgement, concurrent duplicate requests, conflicting reuse, cancellation, navigation, popup reopen and expiry. File export, simulated acceptance or UI feedback alone cannot establish delivery.


[ADD v02.223] [Section 15.7](15-native-desktop-gui-vulkan-gpu-ownership.md#157-internal_diagnostics-and-standalone-palmistry) binds new native GUI actions/states/errors, actual Vulkan backend and shared GPU memory/lifetime failures to the existing internal_diagnostics/Palmistry paths. Typed allowlists, privacy, stable identity/correlation and normal owned acknowledgement/drain requirements remain unchanged.
