/// <reference types="vite/client" />
/// <reference types="vite-plugin-pwa/client" />

interface ImportMetaEnv {
  /** "1" lets a dev server use the mock signer. Ignored in production builds. */
  readonly VITE_DEMO_SIGNER?: string;
}
