import { lazy, StrictMode, Suspense } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
import { App } from "./App";
import { AuthProvider } from "./auth/AuthProvider";
import { SetupStatusProvider } from "./setup/useSetupStatus";
import { ThemeProvider } from "./settings/ThemeContext";
import { ToastProvider } from "./components/Toast";
import { RouteErrorBoundary } from "./components/RouteBoundary";
import { takePairFallback } from "./pairFallback";
// Token contract, base, then the shared primitives (v3): tokens define the
// custom properties every later sheet reads, base owns the reset, fonts,
// background field and focus ring, primitives owns every shared component
// class, and shell owns the frame around a page (.app/.topbar/.rail/.main).
// The remaining sheets keep their previous order.
import "./styles/tokens.css";
import "./styles/base.css";
import "./styles/primitives.css";
import "./styles/shell.css";
import "./styles.css";
import "./styles/components.css";
import "./components/layout.css";
// styles/admin.css is deliberately NOT imported here (#386): it is 48 KB of the
// 165 KB base CSS bundle and admin-only, while the admin JS has been lazily
// split since #139. It is imported by pages/admin/AdminLayout.tsx instead, so
// Vite emits it as a separate stylesheet that loads with the admin chunk.
// The pre-auth surface (login / register / setup) loads its sheet with its own
// lazy chunk (pages/auth/AuthCard.tsx), so it still lands after these sheets.

const root = document.getElementById("root");
if (!root) throw new Error("#root element not found");

// A pairing code opened by a phone's camera: its own tree, with no provider that
// would call the API (pairFallback.ts).
const DevicePairFallback = lazy(() =>
  import("./pages/DevicePairFallback").then((m) => ({ default: m.DevicePairFallback }))
);
const pairFallback = takePairFallback();
// Firefox sends a request made on pagehide during a reload or close only if the
// document had a pagehide listener from the start; PairDevicePage needs it.
window.addEventListener("pagehide", () => {});

const app = (
  <StrictMode>
    <BrowserRouter>
      {/* #521: the provider stack (auth/setup/theme/toast) sat ABOVE the only
          error boundary (RouteErrorBoundary lives inside App, wrapping
          <Routes>). A throw during any provider's render or initial effect —
          AuthProvider init being the plausible one — was uncaught and produced
          a silent blank page. This boundary now covers the whole stack. */}
      <RouteErrorBoundary>
        <ThemeProvider>
          <AuthProvider>
            <SetupStatusProvider>
              <ToastProvider>
                <App />
              </ToastProvider>
            </SetupStatusProvider>
          </AuthProvider>
        </ThemeProvider>
      </RouteErrorBoundary>
    </BrowserRouter>
  </StrictMode>
);

createRoot(root).render(
  pairFallback ? (
    <StrictMode>
      <RouteErrorBoundary>
        <ThemeProvider>
          <Suspense fallback={null}>
            <DevicePairFallback />
          </Suspense>
        </ThemeProvider>
      </RouteErrorBoundary>
    </StrictMode>
  ) : (
    app
  ),
);
