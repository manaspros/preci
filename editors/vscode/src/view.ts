// The tree of the last run's checks, in the Explorer. Every icon has its state in words next to it.

import * as vscode from "vscode";

import type { Problem } from "./problems";
import { describe, type Check, type Report } from "./preci";

export class ChecksView implements vscode.TreeDataProvider<vscode.TreeItem> {
  private readonly changed = new vscode.EventEmitter<void>();
  readonly onDidChangeTreeData = this.changed.event;
  private checks: Check[] = [];
  private problems: Problem[] = [];

  show(report: Report | undefined, problems: Problem[]): void {
    this.checks = report?.checks ?? [];
    this.problems = problems;
    this.changed.fire();
  }

  getTreeItem(item: vscode.TreeItem): vscode.TreeItem {
    return item;
  }

  getChildren(parent?: vscode.TreeItem): vscode.TreeItem[] {
    if (parent) return this.problems.filter((p) => p.check === parent.id).map(problemItem);
    const items = this.checks.map((c) => this.checkItem(c));
    if (this.problems.some((p) => p.check === "guard")) {
      const guard = new vscode.TreeItem("Guard flags", vscode.TreeItemCollapsibleState.Expanded);
      guard.id = "guard";
      guard.iconPath = new vscode.ThemeIcon("shield");
      items.unshift(guard);
    }
    return items;
  }

  private checkItem(c: Check): vscode.TreeItem {
    const failed = c.status === "failed" || c.status === "timed_out";
    const children = this.problems.some((p) => p.check === c.name);
    const item = new vscode.TreeItem(
      c.name,
      !children
        ? vscode.TreeItemCollapsibleState.None
        : failed
          ? vscode.TreeItemCollapsibleState.Expanded
          : vscode.TreeItemCollapsibleState.Collapsed,
    );
    item.id = c.name;
    item.description = `${describe(c)}, ${(c.durationMs / 1000).toFixed(1)}s`;
    item.iconPath = new vscode.ThemeIcon(failed ? "error" : c.status === "skipped" ? "circle-slash" : "pass");
    return item;
  }
}

function problemItem(problem: Problem): vscode.TreeItem {
  const item = new vscode.TreeItem(problem.message);
  item.tooltip = problem.message;
  item.iconPath = new vscode.ThemeIcon(problem.severity);
  item.description = problem.severity;
  if (problem.path) {
    const at = new vscode.Range(problem.line, 0, problem.line, 0);
    item.command = {
      command: "vscode.open",
      title: "Open",
      arguments: [vscode.Uri.file(problem.path), { selection: at }],
    };
  }
  return item;
}
