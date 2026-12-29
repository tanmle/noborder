import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { AgentSign } from "./AgentSign";
import "./styles.css";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    {window.__NOBORDER_AGENT__ ? <AgentSign from={window.__NOBORDER_AGENT__} /> : <App />}
  </React.StrictMode>
);
