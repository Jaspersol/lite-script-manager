import { mount } from "svelte";
import App from "./App.svelte";
import "./app.css";
import { initLocale } from "./lib/i18n.svelte";

void initLocale();
mount(App, { target: document.getElementById("app")! });
