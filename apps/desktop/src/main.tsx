import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import "./styles.css";

interface ErrorBoundaryState {
  hasError: boolean;
  message: string;
}

class AppErrorBoundary extends React.Component<
  { children: React.ReactNode },
  ErrorBoundaryState
> {
  state: ErrorBoundaryState = { hasError: false, message: "" };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return {
      hasError: true,
      message: error?.message || String(error),
    };
  }

  componentDidCatch(error: Error, info: React.ErrorInfo) {
    console.error("Unhandled UI error:", error, info.componentStack);
  }

  handleRetry = () => {
    this.setState({ hasError: false, message: "" });
  };

  handleReload = () => {
    window.location.reload();
  };

  render() {
    if (this.state.hasError) {
      return (
        <div
          style={{
            minHeight: "100vh",
            display: "grid",
            placeItems: "center",
            padding: 24,
            background: "var(--bg-root)",
            color: "var(--text-primary)",
          }}
        >
          <div
            className="card"
            style={{ maxWidth: 480, width: "100%", textAlign: "center" }}
          >
            <h2 style={{ marginTop: 0 }}>界面遇到异常</h2>
            <p className="page-desc" style={{ marginBottom: 16, wordBreak: "break-word" }}>
              {this.state.message || "发生未知渲染错误，请重试或刷新页面。"}
            </p>
            <div className="toolbar-group" style={{ justifyContent: "center" }}>
              <button className="btn" onClick={this.handleRetry}>
                重试渲染
              </button>
              <button className="btn btn-primary" onClick={this.handleReload}>
                刷新页面
              </button>
            </div>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <AppErrorBoundary>
      <App />
    </AppErrorBoundary>
  </React.StrictMode>
);
