import { Component, type ErrorInfo, type ReactNode } from "react";
import { showCrash } from "../crash";

interface Props {
  children: ReactNode;
}

interface State {
  error: Error | null;
}

/**
 * Keeps a broken render from taking the whole window down to a blank page.
 * The detail (including React's component stack, which names the guilty
 * component) goes to the on-screen crash overlay from `crash.ts`, so there is
 * one place to look rather than a hidden devtools console.
 */
export class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    // eslint-disable-next-line no-console
    console.error("AuthorLeads UI crashed:", error, info.componentStack);
    showCrash(
      "React render error",
      `${error.stack ?? error}\n\ncomponent stack:${
        info.componentStack ?? " (none)"
      }`,
    );
  }

  render() {
    // The overlay from `crash.ts` is already showing the detail; render
    // nothing rather than duplicating it.
    return this.state.error ? null : this.props.children;
  }
}
