// SPDX-License-Identifier: AGPL-3.0-or-later
//! Left navigation. Two-tier hierarchy:
//!
//! - **Workspaces** — user-created entities whose `type` selects the
//!   workspace-interior workflow (the base library view, 3D Texturing, or
//!   Music Library). Users can create, rename, reorder, and configure them;
//!   manual and smart collections beyond the workflow types are still deferred.
//! - **Library**
//!     - **Sources** — pinned source folders (any library root or subfolder
//!       thereof). User-driven via the "Pin source" button at the bottom of
//!       the subsection.
//!     - **Types** — one page per media category (Images, Videos, Animations,
//!       Audio, Models, Other). Each is a pre-filtered Library view.
//! - **Management**
//!     - **Functions** — Plugins manager + Automations.
//!     - **Settings** — split into subsections (Library Roots, Appearance,
//!       General). The existing roots-management UX lives under Library Roots.
//!     - **App** — Stats (startup-time breakdown and other diagnostics),
//!       Keybinds (keyboard-shortcut reference), and About. These describe
//!       the running app itself, separate from user-configurable Settings.
//!
//! Clicking the Garnet logo/title returns to the all-assets root view.

import { useEffect, useMemo, useState } from "react";
import { NavLink, Link, useNavigate, useParams } from "react-router-dom";
import { Reorder } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openPath } from "@tauri-apps/plugin-opener";
import type { IconType } from "react-icons";
import {
	HiBolt,
	HiChartBar,
	HiCog6Tooth,
	HiCommandLine,
	HiCube,
	HiDocument,
	HiDocumentArrowUp,
	HiDocumentDuplicate,
	HiEllipsisHorizontalCircle,
	HiFilm,
	HiFolder,
	HiFolderOpen,
	HiFolderPlus,
	HiGlobeAlt,
	HiInformationCircle,
	HiMusicalNote,
	HiPencilSquare,
	HiPhoto,
	HiPlus,
	HiPuzzlePiece,
	HiSparkles,
	HiSquares2X2,
	HiSwatch,
	HiTrash,
} from "react-icons/hi2";
import { confirm } from "@/components/ConfirmDialog";
import { openContextMenu } from "@/components/ContextMenu";
import { openPathAdHoc, pickFileToPreview } from "@/lib/ephemeral";
import { useRecentFilesStore } from "@/stores/recentFilesStore";
import {
	NewWorkspaceDialog,
	type NewWorkspaceOptions,
} from "@/components/NewWorkspaceDialog";
import { WorkspaceSettingsDialog } from "@/components/WorkspaceSettingsDialog";
import { prompt } from "@/components/PromptDialog";
import type { PinnedSource, Workspace } from "@/lib/tauri";
import { workspaceTypeMeta } from "@/lib/workspaceTypes";
import { useLibraryStore } from "@/stores/libraryStore";
import { usePinnedSourcesStore } from "@/stores/pinnedSourcesStore";
import { useWorkspacesStore } from "@/stores/workspacesStore";

export function Sidebar() {
	const {
		sources,
		refresh,
		pin,
		unpin,
		error: pinError,
	} = usePinnedSourcesStore();
	const roots = useLibraryStore((s) => s.roots);
	const recentFiles = useRecentFilesStore((s) => s.recents);
	const workspaces = useWorkspacesStore((s) => s.workspaces);
	const refreshWorkspaces = useWorkspacesStore((s) => s.refresh);
	const createWorkspace = useWorkspacesStore((s) => s.create);
	const renameWorkspace = useWorkspacesStore((s) => s.rename);
	const updateWorkspaceConfig = useWorkspacesStore((s) => s.updateConfig);
	const setWorkspacesOrder = useWorkspacesStore((s) => s.setOrder);
	const persistWorkspacesOrder = useWorkspacesStore((s) => s.persistOrder);
	const removeWorkspace = useWorkspacesStore((s) => s.remove);
	const navigate = useNavigate();
	const params = useParams<{ id?: string }>();
	const activeSourceId = params.id ? Number(params.id) : null;
	const [newWorkspaceOpen, setNewWorkspaceOpen] = useState(false);
	const [settingsWorkspace, setSettingsWorkspace] = useState<Workspace | null>(
		null,
	);

	useEffect(() => {
		void refresh();
		void refreshWorkspaces();
	}, [refresh, refreshWorkspaces]);

	async function handleCreateWorkspace(
		name: string,
		type: string,
		opts: NewWorkspaceOptions,
	) {
		const ws = await createWorkspace(name, type);
		if (!ws) return;
		if (opts.rootFolder || opts.fileFilters) {
			await updateWorkspaceConfig(ws.id, {
				rootFolder: opts.rootFolder ?? undefined,
				fileFilters: opts.fileFilters ?? undefined,
			});
		}
		navigate(`/workspaces/${ws.id}`);
	}

	async function handleRenameWorkspace(ws: Workspace) {
		const next = await prompt({
			title: "Rename workspace",
			initialValue: ws.name,
			confirmLabel: "Rename",
			validate: (v) => (v.trim() ? null : "Name cannot be empty"),
		});
		if (next === null) return;
		await renameWorkspace(ws.id, next.trim());
	}

	async function handleDeleteWorkspace(ws: Workspace) {
		const ok = await confirm({
			title: "Delete workspace?",
			message: `"${ws.name}" will be removed. Your files and library are not affected.`,
			confirmLabel: "Delete",
			danger: true,
		});
		if (!ok) return;
		if (params.id && Number(params.id) === ws.id)
			navigate("/", { replace: true });
		await removeWorkspace(ws.id);
	}

	function handleWorkspaceContextMenu(event: React.MouseEvent, ws: Workspace) {
		openContextMenu(event, [
			{
				label: "Settings…",
				icon: HiCog6Tooth,
				onClick: () => setSettingsWorkspace(ws),
			},
			{
				label: "Rename…",
				icon: HiPencilSquare,
				onClick: () => handleRenameWorkspace(ws),
			},
			{ kind: "separator" },
			{
				label: "Delete",
				icon: HiTrash,
				danger: true,
				onClick: () => handleDeleteWorkspace(ws),
			},
		]);
	}

	async function handleRemovePin(source: PinnedSource) {
		const ok = await confirm({
			title: "Remove pinned source?",
			message: `“${source.name}” will be removed from the sidebar. The folder and its files are not affected.`,
			confirmLabel: "Remove pin",
			danger: true,
		});
		if (!ok) return;
		// If the user is currently viewing the source about to be removed,
		// drop them back to All Sources so the view doesn't show a stale filter.
		if (activeSourceId === source.id) navigate("/", { replace: true });
		await unpin(source.id);
	}

	function handlePinnedSourceContextMenu(
		event: React.MouseEvent,
		source: PinnedSource,
	) {
		openContextMenu(event, [
			{
				label: "Open folder",
				icon: HiFolderOpen,
				onClick: () => openPath(source.abs_path).catch(() => undefined),
			},
			{ kind: "separator" },
			{
				label: "Remove pin",
				icon: HiTrash,
				danger: true,
				onClick: () => handleRemovePin(source),
			},
		]);
	}

	// Pre-pick a sensible starting directory for the folder picker: the most
	// recently-added library root, if any.
	const defaultPickerPath = useMemo(() => {
		if (roots.length === 0) return undefined;
		return roots[roots.length - 1].path;
	}, [roots]);

	async function handleOpenFile() {
		await pickFileToPreview((to) => navigate(to));
	}

	// Recently-opened ad-hoc files live in the "Open File…" right-click menu
	// rather than as always-visible sidebar rows, to keep the sidebar tidy.
	function handleOpenFileContextMenu(event: React.MouseEvent) {
		const recents = recentFiles.slice(0, 10);
		openContextMenu(
			event,
			recents.length === 0
				? [{ label: "No recent files", disabled: true, onClick: () => {} }]
				: recents.map((file) => ({
						label: file.name,
						icon: HiDocument,
						onClick: () => openPathAdHoc(file.path, navigate),
					})),
		);
	}

	async function handlePinSource() {
		const selected = await openDialog({
			directory: true,
			multiple: false,
			defaultPath: defaultPickerPath,
			title: "Pin a folder inside one of your library roots",
		});
		if (typeof selected !== "string") return;
		await pin(selected);
	}

	return (
		<aside className="w-60 shrink-0 bg-base-100 border-r border-base-300 flex flex-col">
			<Link
				to="/"
				className="px-4 py-3.5 border-b border-base-300 flex items-center gap-2.5 hover:bg-base-200/60 transition-colors"
			>
				<div
					className="brand-mark size-7 shrink-0 select-none"
					aria-hidden="true"
				/>
				<div className="min-w-0">
					<div className="text-base font-semibold tracking-tight leading-none">
						Garnet
					</div>
				</div>
			</Link>

			<nav className="flex-1 overflow-y-auto py-3 px-2 divide-y divide-base-300 [&>*]:py-6 [&>*:first-child]:pt-1 [&>*:first-child]:pb-3 [&>*:last-child]:pb-2">
				{/* Ad-hoc open: deliberately above Workspaces and outside the
				    Library group — it's a one-off "look at this loose file,"
				    not a curation of the library (cf. Pin source). */}
				<div>
					<ul className="flex flex-col gap-0.5 pl-1">
						<NavAction
							icon={HiDocumentArrowUp}
							onClick={handleOpenFile}
							onContextMenu={handleOpenFileContextMenu}
						>
							Open File…
						</NavAction>
					</ul>
				</div>

				<NavGroup title="Workspaces">
					{/* Drag-to-reorder via motion's Reorder. `onReorder` updates
					    the store live during the drag; `onDragEnd` on each item
					    persists the final order. The "New workspace" action sits
					    inside the group but isn't a Reorder.Item, so it stays put
					    at the bottom and isn't draggable. */}
					<Reorder.Group
						as="ul"
						axis="y"
						values={workspaces}
						onReorder={setWorkspacesOrder}
						className="flex flex-col gap-0.5 pl-1"
					>
						{workspaces.map((w) => (
							<WorkspaceNavItem
								key={w.id}
								workspace={w}
								onCommit={persistWorkspacesOrder}
								onContextMenu={(e) => handleWorkspaceContextMenu(e, w)}
							/>
						))}
						<NavAction icon={HiPlus} onClick={() => setNewWorkspaceOpen(true)}>
							New workspace
						</NavAction>
					</Reorder.Group>
				</NavGroup>

				<NavGroup title="Library">
					<NavSection title="Sources">
						{/* "All Sources" is the default landing view at /,
						    showing every asset across every library root. It's
						    deliberately non-editable — it isn't backed by a
						    pinned_sources row and there's no unpin affordance. */}
						<NavItem to="/" icon={HiGlobeAlt} end>
							All Sources
						</NavItem>
						{sources.map((s) => (
							<NavItem
								key={s.id}
								to={`/sources/${s.id}`}
								icon={s.relative_path === "" ? HiFolder : HiFolderOpen}
								onContextMenu={(e) => handlePinnedSourceContextMenu(e, s)}
							>
								{s.name}
							</NavItem>
						))}
						<NavAction icon={HiFolderPlus} onClick={handlePinSource}>
							Pin source
						</NavAction>
						{pinError && (
							<li className="px-2 py-1 text-[10px] text-error/90 break-words">
								{pinError}
							</li>
						)}
					</NavSection>

					<NavSection title="Types">
						<NavItem to="/types/images" icon={HiPhoto}>
							Images
						</NavItem>
						<NavItem to="/types/videos" icon={HiFilm}>
							Videos
						</NavItem>
						<NavItem to="/types/audio" icon={HiMusicalNote}>
							Audio
						</NavItem>
						<NavItem to="/types/models" icon={HiCube}>
							Models
						</NavItem>
						<NavItem to="/types/animations" icon={HiSparkles}>
							Animations
						</NavItem>
						<NavItem to="/types/other" icon={HiEllipsisHorizontalCircle}>
							Other
						</NavItem>
					</NavSection>

					<NavSection title="Tools">
						<NavItem to="/duplicates" icon={HiDocumentDuplicate}>
							Duplicates
						</NavItem>
					</NavSection>
				</NavGroup>

				<NavGroup title="Management">
					<NavSection title="Functions">
						<NavItem to="/functions/plugins" icon={HiPuzzlePiece}>
							Plugins
						</NavItem>
						<NavItem to="/functions/automations" icon={HiBolt}>
							Automations
						</NavItem>
					</NavSection>

					<NavSection title="Settings">
						<NavItem to="/settings/library" icon={HiFolder}>
							Library Roots
						</NavItem>
						<NavItem to="/settings/appearance" icon={HiSwatch}>
							Appearance
						</NavItem>
						<NavItem to="/settings/general" icon={HiCog6Tooth}>
							General
						</NavItem>
					</NavSection>

					<NavSection title="App">
						<NavItem to="/app/stats" icon={HiChartBar}>
							Stats
						</NavItem>
						<NavItem to="/app/keybinds" icon={HiCommandLine}>
							Keybinds
						</NavItem>
						<NavItem to="/app/about" icon={HiInformationCircle}>
							About
						</NavItem>
					</NavSection>
				</NavGroup>
			</nav>

			<footer className="p-3 text-[10px] text-base-content/40 border-t border-base-300 flex items-center justify-between">
				<span>v{__APP_VERSION__}</span>
				<HiSquares2X2 className="size-3 opacity-60" />
			</footer>

			<NewWorkspaceDialog
				open={newWorkspaceOpen}
				onClose={() => setNewWorkspaceOpen(false)}
				onCreate={handleCreateWorkspace}
			/>
			<WorkspaceSettingsDialog
				workspace={settingsWorkspace}
				onClose={() => setSettingsWorkspace(null)}
			/>
		</aside>
	);
}

function NavGroup({
	title,
	children,
}: { title: string; children: React.ReactNode }) {
	return (
		<div>
			<div className="text-xs uppercase tracking-wider text-base-content/70 px-2 mb-4 font-bold">
				{title}
			</div>
			<div className="space-y-3">{children}</div>
		</div>
	);
}

function NavSection({
	title,
	children,
}: { title: string; children: React.ReactNode }) {
	return (
		<div>
			<div className="text-[10px] uppercase tracking-wider text-base-content/40 px-3 mb-1 font-semibold">
				{title}
			</div>
			<ul className="flex flex-col gap-0.5 pl-1">{children}</ul>
		</div>
	);
}

function NavItem({
	to,
	icon: Icon,
	children,
	end,
	onContextMenu,
}: {
	to: string;
	icon: IconType;
	children: React.ReactNode;
	/** Pass through to NavLink — required when the route is `/` so partial
	 * prefix matches against deeper routes don't keep the item highlighted. */
	end?: boolean;
	onContextMenu?: (e: React.MouseEvent) => void;
}) {
	return (
		<li>
			<NavLink
				to={to}
				end={end}
				onContextMenu={onContextMenu}
				className={({ isActive }) =>
					`flex items-center gap-2 px-2 py-1.5 rounded transition-colors ${
						isActive
							? "bg-primary/15 text-primary"
							: "text-base-content/80 hover:bg-base-200 hover:text-base-content"
					}`
				}
			>
				<Icon className="size-4 shrink-0" />
				<span className="truncate">{children}</span>
			</NavLink>
		</li>
	);
}

/** A workspace row in the sidebar: a draggable Reorder.Item wrapping the same
 *  NavLink styling as NavItem. Kept separate from NavItem because only
 *  workspaces are reorderable. */
function WorkspaceNavItem({
	workspace,
	onCommit,
	onContextMenu,
}: {
	workspace: Workspace;
	onCommit: () => void;
	onContextMenu?: (e: React.MouseEvent) => void;
}) {
	const Icon = workspaceTypeMeta(workspace.type).icon;
	return (
		<Reorder.Item value={workspace} as="li" onDragEnd={onCommit}>
			<NavLink
				to={`/workspaces/${workspace.id}`}
				onContextMenu={onContextMenu}
				className={({ isActive }) =>
					`flex items-center gap-2 px-2 py-1.5 rounded transition-colors ${
						isActive
							? "bg-primary/15 text-primary"
							: "text-base-content/80 hover:bg-base-200 hover:text-base-content"
					}`
				}
			>
				<Icon className="size-4 shrink-0" />
				<span className="truncate">{workspace.name}</span>
			</NavLink>
		</Reorder.Item>
	);
}

function NavAction({
	icon: Icon,
	children,
	onClick,
	onContextMenu,
	disabled,
}: {
	icon: IconType;
	children: React.ReactNode;
	onClick?: () => void;
	onContextMenu?: (e: React.MouseEvent) => void;
	disabled?: boolean;
}) {
	return (
		<li>
			<button
				type="button"
				onClick={onClick}
				onContextMenu={onContextMenu}
				disabled={disabled}
				className="w-full flex items-center gap-2 px-2 py-1.5 rounded text-base-content/55 hover:bg-base-200 hover:text-base-content/85 disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
			>
				<Icon className="size-3.5 shrink-0" />
				<span className="truncate">{children}</span>
			</button>
		</li>
	);
}
