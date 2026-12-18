using Browsingway.Common.Ipc;
using Dalamud.Bindings.ImGui;
using Dalamud.Game.ClientState.Objects.Enums;
using Dalamud.Interface.Textures;
using Dalamud.Interface.Utility;
using System.Collections.Concurrent;
using System.Numerics;

namespace Browsingway;

/// <summary>
/// One overlay window: owns its renderer process, draws its frames with ImGui, forwards
/// input, and shows the UI Servo leaves to the embedder (select popups, JS dialogs).
/// </summary>
internal sealed class Overlay : IDisposable
{
	private const int MaxRestarts = 5;
	private static readonly TimeSpan HealthyAfter = TimeSpan.FromSeconds(5);
	private static readonly Vector2 DefaultSize = new(640, 480);
	private static readonly TimeSpan ResizeTimeout = TimeSpan.FromSeconds(2);
	private const int MaxTextureSize = 16384;

	private readonly InlayConfiguration _overlayConfig;
	private readonly string _pluginDir;
	private readonly string _storageDir;
	private readonly ISharedImmediateTexture? _texErrorIcon;

	// Renderer events arrive on thread-pool threads and are applied at the start of Render().
	private readonly ConcurrentQueue<Action> _pending = new();

	private RenderProcess? _renderProcess;
	private FrameSource? _frame;
	private Exception? _frameError;
	private bool _failed;
	private int _restartCount;
	private bool _devTools;

	private bool _created;
	private Vector2 _size;
	// The renderer answers a resize with a new FrameBuffer. It does not when the size it ends up
	// with is unchanged or the resize failed, so a resize also counts as answered after a while.
	private (int Width, int Height) _sentSize;
	private DateTime? _resizeSentAt;
	private bool? _sentVisible;
	private bool? _sentFocus;

	private bool _captureCursor = true;
	private ImGuiMouseCursor _cursor;
	private bool _mouseInWindow;
	private bool _windowFocused;
	private long _timeLastInCombat;

	private PendingSelect? _select;
	private PendingDialog? _dialog;

	public Overlay(InlayConfiguration overlayConfig, string pluginDir, string pluginConfigDir)
	{
		_overlayConfig = overlayConfig;
		_pluginDir = pluginDir;
		_storageDir = Path.Combine(pluginConfigDir, "storage", overlayConfig.Guid.ToString("N"));
		_texErrorIcon = Services.TextureProvider.GetFromFile(Path.Combine(pluginDir, "dead.png"));
		StartRenderer();
	}

	public Guid RenderGuid => _overlayConfig.Guid;

	public void Dispose()
	{
		StopRenderer();
	}

	#region renderer lifecycle

	private void StartRenderer()
	{
		_created = false;
		_size = Vector2.Zero;
		_sentSize = default;
		_resizeSentAt = null;
		_sentVisible = null;
		_sentFocus = null;
		_captureCursor = true;
		try
		{
			RenderProcess process = new(_overlayConfig.Guid, _pluginDir, _storageDir, _devTools);
			Subscribe(process);
			_renderProcess = process;
			process.Start();
		}
		catch (Exception e)
		{
			Services.PluginLog.Error(e, $"Could not start the renderer for overlay '{_overlayConfig.Name}'");
			_frameError = e;
			_failed = true;
		}
	}

	/// <summary>
	/// Renderer events are applied on the framework thread, and only while that process is still
	/// the current one: a renderer being replaced keeps talking until it has exited.
	/// </summary>
	private void Subscribe(RenderProcess process)
	{
		Action<T> Current<T>(Action<T> apply) => msg => _pending.Enqueue(() =>
		{
			if (process == _renderProcess) apply(msg);
		});

		process.Rpc.RendererReady += Current<RendererReadyMessage>(_ => Services.PluginLog.Info($"Renderer for '{_overlayConfig.Name}' ready"));
		process.Rpc.FrameBuffer += Current<FrameBufferMessage>(OnFrameBuffer);
		process.Rpc.SetCursor += Current<SetCursorMessage>(msg => SetCursor(msg.Cursor));
		process.Rpc.ShowSelect += Current<ShowSelectMessage>(msg => _select = new PendingSelect(msg));
		process.Rpc.ShowDialog += Current<ShowDialogMessage>(msg => _dialog = new PendingDialog(msg));
		process.Rpc.HideControl += Current<HideControlMessage>(msg => HideControl(msg.ControlId));
		process.Rpc.DevTools += Current<DevToolsMessage>(msg => OnDevTools(msg.Port));
		process.Exited += () => Current<RenderProcess>(OnRendererExited)(process);
	}

	private void StopRenderer()
	{
		_frame?.Dispose();
		_frame = null;
		_select = null;
		_dialog = null;
		_renderProcess?.Dispose();
		_renderProcess = null;
	}

	/// <summary>Restarts the renderer (Reload of a crashed overlay, dev tools).</summary>
	public void Restart()
	{
		StopRenderer();
		_failed = false;
		_frameError = null;
		_restartCount = 0;
		StartRenderer();
	}

	private void OnRendererExited(RenderProcess process)
	{
		bool wasHealthy = DateTime.Now - process.StartTime > HealthyAfter;
		_restartCount = wasHealthy ? 1 : _restartCount + 1;
		StopRenderer();
		if (_restartCount > MaxRestarts)
		{
			Services.PluginLog.Error($"Renderer for '{_overlayConfig.Name}' keeps crashing - check the log. Use Reload to try again.");
			_failed = true;
			return;
		}

		Services.PluginLog.Error($"Renderer for '{_overlayConfig.Name}' exited unexpectedly, restarting (attempt {_restartCount}/{MaxRestarts}).");
		StartRenderer();
	}

	private void OnFrameBuffer(FrameBufferMessage msg)
	{
		_resizeSentAt = null;
		FrameSource? old = _frame;
		try
		{
			_frame = new FrameSource(msg);
			_frameError = null;
		}
		catch (Exception e)
		{
			Services.PluginLog.Error(e, $"Could not open the frame channel of '{_overlayConfig.Name}'");
			_frame = null;
			_frameError = e;
		}

		old?.Dispose();
	}

	private void OnDevTools(ushort port)
	{
		Services.Chat.Print(
			$"[Browsingway] Dev tools for '{_overlayConfig.Name}' listen on 127.0.0.1:{port}. " +
			"In Firefox open about:debugging, add this address under 'Network Location' and connect.");
	}

	#endregion

	#region commands from settings

	public void Navigate(string newUrl)
	{
		if (_failed)
		{
			// "Reload" on a crashed overlay starts a fresh renderer.
			Restart();
			return;
		}

		_renderProcess?.Rpc.Navigate(newUrl);
	}

	public void InjectUserCss(string css) => _renderProcess?.Rpc.InjectUserCss(css);

	public void Zoom(float zoom) => _renderProcess?.Rpc.Zoom(zoom);

	public void Mute(bool mute) => _renderProcess?.Rpc.Mute(mute);

	public void Framerate(int framerate) => _renderProcess?.Rpc.Framerate(framerate);

	/// <summary>
	/// "Open Dev Tools": Servo's devtools server (Firefox remote protocol) only starts with
	/// the engine, so the renderer is restarted with it enabled the first time.
	/// </summary>
	public void Debug()
	{
		if (_devTools && _renderProcess is not null)
		{
			_renderProcess.Rpc.Debug();
			return;
		}

		_devTools = true;
		Restart();
	}

	#endregion

	public void SetCursor(Cursor cursor)
	{
		_captureCursor = cursor != Cursor.BrowsingwayNoCapture;
		_cursor = DecodeCursor(cursor);
	}

	public (bool, long) WndProcMessage(WindowsMessage msg, ulong wParam, long lParam)
	{
		if (msg == WindowsMessage.WM_LBUTTONDOWN)
		{
			// this message is only generated when someone clicked on an non ImGui window, meaning we want to loose focus here
			_windowFocused = false;
		}

		// Bail if we're not focused or we're typethrough
		if (!_windowFocused || _overlayConfig.TypeThrough || _overlayConfig.ClickThrough) { return (false, 0); }

		KeyEventType? eventType = msg switch
		{
			WindowsMessage.WM_KEYDOWN => KeyEventType.KeyDown,
			WindowsMessage.WM_SYSKEYDOWN => KeyEventType.KeyDown,
			WindowsMessage.WM_KEYUP => KeyEventType.KeyUp,
			WindowsMessage.WM_SYSKEYUP => KeyEventType.KeyUp,
			WindowsMessage.WM_CHAR => KeyEventType.Character,
			WindowsMessage.WM_SYSCHAR => KeyEventType.Character,
			_ => null
		};

		// If the event isn't something we're tracking, bail early with no capture
		if (eventType == null) { return (false, 0); }

		_renderProcess?.Rpc.KeyEvent((int)msg, (int)wParam, (int)lParam);

		// We've handled the input, signal. For these message types, `0` signals a capture.
		return (true, 0);
	}

	public void Render()
	{
		while (_pending.TryDequeue(out Action? action))
		{
			action();
		}

		bool visible = !(_overlayConfig.Hidden || _overlayConfig.Disabled || HiddenByCombatFlags() ||
		                 (_overlayConfig.HideInPvP && Services.ClientState.IsPvP));
		if (_created && _sentVisible != visible)
		{
			// Hidden overlays keep running (scripts, websockets) but stop painting.
			_renderProcess?.Rpc.Visibility(visible);
			_sentVisible = visible;
		}

		if (!visible)
		{
			_mouseInWindow = false;
			CreateHiddenOverlay();
			RenderDialog();
			return;
		}

		ImGui.SetNextWindowSize(DefaultSize, ImGuiCond.FirstUseEver);
		ImGui.Begin($"{_overlayConfig.Name}###{_overlayConfig.Guid}", GetWindowFlags());

		if (_overlayConfig.Fullscreen)
		{
			var screen = ImGui.GetMainViewport();

			// ImGui always leaves a 1px transparent border around the window, so we need to account for that.
			var fsPos = new Vector2(screen.WorkPos.X - 1, screen.WorkPos.Y - 1);
			var fsSize = new Vector2(screen.Size.X + 2 - fsPos.X, screen.Size.Y + 2 - fsPos.Y);

			if (ImGui.GetWindowPos() != fsPos)
			{
				ImGui.SetWindowPos(fsPos, ImGuiCond.Always);
			}

			if (_size.X != fsSize.X || _size.Y != fsSize.Y)
			{
				ImGui.SetWindowSize(fsSize, ImGuiCond.Always);
			}
		}

		HandleWindowSize();

		if (_frame != null && !_failed)
		{
			HandleMouseEvent();

			ImGui.PushStyleVar(ImGuiStyleVar.Alpha, _overlayConfig.Opacity / 100f);
			_frame.Render();
			ImGui.PopStyleVar();

			RenderSelectPopup();
		}
		else if (_failed || _frameError != null)
		{
			RenderError();
		}

		ImGui.End();
		RenderDialog();
	}

	private void RenderError()
	{
		if (_texErrorIcon is null)
		{
			return;
		}

		float lineHeight = ImGui.GetTextLineHeight();
		float size = float.Max(float.Min(_size.X - lineHeight * 3, _size.Y - lineHeight * 3), lineHeight);
		ImGui.NewLine();
		ImGuiHelpers.CenterCursorFor(size);
		ImGui.Image(_texErrorIcon.GetWrapOrEmpty().Handle, new Vector2(size, size));

		ImGui.PushStyleColor(ImGuiCol.Text, 0xFF0000FF);
		if (_frameError is not null)
		{
			ImGuiHelpers.CenteredText("An error occured while building the browser overlay texture:");
			ImGuiHelpers.CenteredText(_frameError.Message);
		}
		else
		{
			ImGuiHelpers.CenteredText("The overlay renderer stopped working. Check the log for more details.");
		}

		ImGui.PopStyleColor();
	}

	private ImGuiWindowFlags GetWindowFlags()
	{
		ImGuiWindowFlags flags = ImGuiWindowFlags.None
		                         | ImGuiWindowFlags.NoTitleBar
		                         | ImGuiWindowFlags.NoCollapse
		                         | ImGuiWindowFlags.NoScrollbar
		                         | ImGuiWindowFlags.NoScrollWithMouse
		                         | ImGuiWindowFlags.NoBringToFrontOnFocus
		                         | ImGuiWindowFlags.NoFocusOnAppearing;

		// ClickThrough / fullscreen is implicitly locked
		bool locked = _overlayConfig.Locked || _overlayConfig.ClickThrough || _overlayConfig.Fullscreen;

		if (locked)
		{
			flags |= ImGuiWindowFlags.None
			         | ImGuiWindowFlags.NoMove
			         | ImGuiWindowFlags.NoResize
			         | ImGuiWindowFlags.NoBackground;
		}

		if (_overlayConfig.ClickThrough || (!_captureCursor && locked))
		{
			flags |= ImGuiWindowFlags.NoMouseInputs | ImGuiWindowFlags.NoNav;
		}

		// don't think user wants a background when they decrease opacity
		if (_overlayConfig.Opacity < 100f)
			flags |= ImGuiWindowFlags.NoBackground;

		return flags;
	}

	private void HandleMouseEvent()
	{
		// Totally skip mouse handling for click through overlays
		if (_renderProcess == null || _overlayConfig.ClickThrough) { return; }

		ImGuiIOPtr io = ImGui.GetIO();
		Vector2 windowPos = ImGui.GetWindowPos();
		Vector2 mousePos = io.MousePos - windowPos - ImGui.GetWindowContentRegionMin();

		// Generally we want to use IsWindowHovered for hit checking, as it takes z-stacking into account -
		// but when cursor isn't being actively captured, imgui will always return false - so fall back
		// so a slightly more naive hover check, just to maintain a bit of flood prevention.
		bool hovered = _captureCursor
			? ImGui.IsWindowHovered()
			: ImGui.IsMouseHoveringRect(windowPos, windowPos + ImGui.GetWindowSize());

		// manage focus
		MouseButton down = EncodeMouseButtons(io.MouseClicked);
		MouseButton double_ = EncodeMouseButtons(io.MouseDoubleClicked);
		MouseButton up = EncodeMouseButtons(io.MouseReleased);
		float wheelX = io.MouseWheelH;
		float wheelY = io.MouseWheel;
		if (down.HasFlag(MouseButton.Primary) || down.HasFlag(MouseButton.Secondary) || down.HasFlag(MouseButton.Tertiary))
		{
			_windowFocused = _mouseInWindow && hovered;
		}

		if (_sentFocus != _windowFocused)
		{
			_renderProcess.Rpc.Focus(_windowFocused);
			_sentFocus = _windowFocused;
		}

		// If the cursor is outside the window, send a final mouse leave then noop
		if (!hovered)
		{
			if (_mouseInWindow)
			{
				_mouseInWindow = false;
				_renderProcess.Rpc.MouseButton(new MouseButtonMessage { Guid = RenderGuid.ToByteArray(), X = mousePos.X, Y = mousePos.Y, Leaving = true });
			}

			return;
		}

		_mouseInWindow = true;

		ImGui.SetMouseCursor(_cursor);

		// If the event boils down to no change, bail before sending
		if (io.MouseDelta == Vector2.Zero && down == MouseButton.None && double_ == MouseButton.None && up == MouseButton.None && wheelX == 0 && wheelY == 0)
		{
			return;
		}

		InputModifier modifier = InputModifier.None;
		if (io.KeyShift) { modifier |= InputModifier.Shift; }

		if (io.KeyCtrl) { modifier |= InputModifier.Control; }

		if (io.KeyAlt) { modifier |= InputModifier.Alt; }

		// Messages are queued and written by a background task; this never blocks the draw thread.
		_renderProcess.Rpc.MouseButton(new MouseButtonMessage
		{
			Guid = RenderGuid.ToByteArray(),
			X = mousePos.X,
			Y = mousePos.Y,
			Down = (uint)down,
			Double = (uint)double_,
			Up = (uint)up,
			WheelX = wheelX,
			WheelY = wheelY,
			Modifier = (byte)modifier
		});
	}

	private void HandleWindowSize()
	{
		Vector2 currentSize = ImGui.GetWindowContentRegionMax() - ImGui.GetWindowContentRegionMin();
		if (currentSize == _size || ResizePending() || _renderProcess is null) { return; }

		_size = currentSize;
		if (!_created)
		{
			SendNewOverlay(currentSize, true);
			return;
		}

		(int Width, int Height) size = RendererSize(currentSize);
		if (size != _sentSize)
		{
			_renderProcess.Rpc.ResizeOverlay(size.Width, size.Height);
			_sentSize = size;
			_resizeSentAt = DateTime.Now;
		}
	}

	/// <summary>The size the renderer will use: whole pixels, clamped like clamp_size in frame.rs.</summary>
	private static (int Width, int Height) RendererSize(Vector2 size) =>
		(Math.Clamp((int)size.X, 1, MaxTextureSize), Math.Clamp((int)size.Y, 1, MaxTextureSize));

	private bool ResizePending() => _resizeSentAt is { } sentAt && DateTime.Now - sentAt < ResizeTimeout;

	/// <summary>
	/// Overlays that start hidden (hidden, out of combat, ...) are still created, at a default
	/// size and not painting, so their scripts run and they are up to date when shown.
	/// </summary>
	private void CreateHiddenOverlay()
	{
		if (_created || _renderProcess is null || _failed)
		{
			return;
		}

		SendNewOverlay(DefaultSize, false);
		_size = DefaultSize;
	}

	private void SendNewOverlay(Vector2 size, bool visible)
	{
		_renderProcess!.Rpc.NewOverlay(new NewOverlayMessage
		{
			Guid = RenderGuid.ToByteArray(),
			Id = _overlayConfig.Name,
			Url = _overlayConfig.Url,
			Width = RendererSize(size).Width,
			Height = RendererSize(size).Height,
			Zoom = _overlayConfig.Zoom,
			Framerate = _overlayConfig.Framerate,
			Muted = _overlayConfig.Muted,
			CustomCss = _overlayConfig.CustomCss,
			DpiScale = NativeMethods.DpiScaleForWindow(DxHandler.WindowHandle),
			Visible = visible
		});
		_created = true;
		_sentSize = RendererSize(size);
		_resizeSentAt = DateTime.Now;
		_sentVisible = visible;
	}

	#region select popups and dialogs

	private sealed class PendingSelect(ShowSelectMessage msg)
	{
		public readonly ShowSelectMessage Message = msg;
		public readonly HashSet<int> Selected = new(msg.Selected ?? new List<int>());
		public bool Opened;
	}

	private sealed class PendingDialog(ShowDialogMessage msg)
	{
		public readonly ShowDialogMessage Message = msg;
		public string Value = msg.DefaultValue ?? "";
	}

	private void HideControl(ulong controlId)
	{
		if (_select?.Message.ControlId == controlId) _select = null;
		if (_dialog?.Message.ControlId == controlId) _dialog = null;
	}

	/// <summary>The popup of a &lt;select&gt;, drawn below the element like a browser would.</summary>
	private void RenderSelectPopup()
	{
		if (_select is not { } select || _renderProcess is null)
		{
			return;
		}

		const string popupId = "##browsingway-select";
		ShowSelectMessage msg = select.Message;
		if (!select.Opened)
		{
			select.Opened = true;
			Vector2 origin = ImGui.GetWindowPos() + ImGui.GetWindowContentRegionMin();
			ImGui.SetNextWindowPos(origin + new Vector2(msg.X, msg.Y + msg.Height), ImGuiCond.Always);
			ImGui.SetNextWindowSizeConstraints(new Vector2(Math.Max(msg.Width, 50), 0), new Vector2(9999, 400));
			ImGui.OpenPopup(popupId);
		}

		if (!ImGui.BeginPopup(popupId))
		{
			// Closed by clicking elsewhere / Escape.
			_renderProcess.Rpc.SelectResult(msg.ControlId, null);
			_select = null;
			return;
		}

		foreach (SelectOption option in msg.Options ?? new List<SelectOption>())
		{
			string label = $"{option.Label}##{option.Index}";
			if (option.IsGroup)
			{
				ImGui.TextDisabled(option.Label ?? "");
				continue;
			}

			bool selected = select.Selected.Contains(option.Index);
			if (msg.Multiple)
			{
				if (option.Disabled) ImGui.BeginDisabled();
				if (ImGui.Checkbox(label, ref selected))
				{
					if (selected) select.Selected.Add(option.Index);
					else select.Selected.Remove(option.Index);
				}

				if (option.Disabled) ImGui.EndDisabled();
			}
			else if (ImGui.Selectable(label, selected, option.Disabled ? ImGuiSelectableFlags.Disabled : ImGuiSelectableFlags.None))
			{
				_renderProcess.Rpc.SelectResult(msg.ControlId, new List<int> { option.Index });
				_select = null;
				ImGui.CloseCurrentPopup();
			}
		}

		if (msg.Multiple && ImGui.Button("OK"))
		{
			_renderProcess.Rpc.SelectResult(msg.ControlId, select.Selected.ToList());
			_select = null;
			ImGui.CloseCurrentPopup();
		}

		ImGui.EndPopup();
	}

	/// <summary>alert()/confirm()/prompt(), clearly labelled as coming from the page.</summary>
	private void RenderDialog()
	{
		if (_dialog is not { } dialog || _renderProcess is null)
		{
			return;
		}

		ShowDialogMessage msg = dialog.Message;
		var viewport = ImGui.GetMainViewport();
		ImGui.SetNextWindowPos(viewport.Pos + viewport.Size / 2, ImGuiCond.Appearing, new Vector2(0.5f, 0.5f));
		bool open = true;
		bool? answer = null;
		if (ImGui.Begin($"Overlay '{_overlayConfig.Name}' says###browsingway-dialog-{_overlayConfig.Guid}", ref open,
			    ImGuiWindowFlags.AlwaysAutoResize | ImGuiWindowFlags.NoCollapse | ImGuiWindowFlags.NoSavedSettings))
		{
			ImGui.TextDisabled("Message from the web page:");
			ImGui.PushTextWrapPos(ImGui.GetFontSize() * 30);
			ImGui.TextWrapped(msg.Message ?? "");
			ImGui.PopTextWrapPos();

			if (msg.Kind == DialogKind.Prompt)
			{
				ImGui.InputText("##value", ref dialog.Value, 4096);
			}

			if (ImGui.Button("OK")) answer = true;
			if (msg.Kind != DialogKind.Alert)
			{
				ImGui.SameLine();
				if (ImGui.Button("Cancel")) answer = false;
			}
		}

		ImGui.End();
		if (!open) answer = false;
		if (answer is { } confirmed)
		{
			_renderProcess.Rpc.DialogResult(msg.ControlId, confirmed, msg.Kind == DialogKind.Prompt && confirmed ? dialog.Value : null);
			_dialog = null;
		}
	}

	#endregion

	#region serde

	private MouseButton EncodeMouseButtons(Span<bool> buttons)
	{
		MouseButton result = MouseButton.None;
		if (buttons[0]) { result |= MouseButton.Primary; }

		if (buttons[1]) { result |= MouseButton.Secondary; }

		if (buttons[2]) { result |= MouseButton.Tertiary; }

		if (buttons[3]) { result |= MouseButton.Fourth; }

		if (buttons[4]) { result |= MouseButton.Fifth; }

		return result;
	}

	private ImGuiMouseCursor DecodeCursor(Cursor cursor)
	{
		// ngl kinda disappointed at the lack of options here
		switch (cursor)
		{
			case Cursor.Default: return ImGuiMouseCursor.Arrow;
			case Cursor.None: return ImGuiMouseCursor.None;
			case Cursor.Pointer: return ImGuiMouseCursor.Hand;

			case Cursor.Text:
			case Cursor.VerticalText:
				return ImGuiMouseCursor.TextInput;

			case Cursor.NResize:
			case Cursor.SResize:
			case Cursor.NsResize:
			case Cursor.RowResize:
				return ImGuiMouseCursor.ResizeNs;

			case Cursor.EResize:
			case Cursor.WResize:
			case Cursor.EwResize:
			case Cursor.ColResize:
				return ImGuiMouseCursor.ResizeEw;

			case Cursor.NeResize:
			case Cursor.SwResize:
			case Cursor.NeswResize:
				return ImGuiMouseCursor.ResizeNesw;

			case Cursor.NwResize:
			case Cursor.SeResize:
			case Cursor.NwseResize:
				return ImGuiMouseCursor.ResizeNwse;

			case Cursor.Move:
			case Cursor.AllScroll:
				return ImGuiMouseCursor.ResizeAll;

			case Cursor.NotAllowed:
			case Cursor.NoDrop:
				return ImGuiMouseCursor.NotAllowed;
		}

		return ImGuiMouseCursor.Arrow;
	}

	private bool HiddenByCombatFlags()
	{
		if (!_overlayConfig.HideOutOfCombat)
		{
			return false;
		}

		if (Services.ObjectTable.LocalPlayer == null)
		{
			return true;
		}

		if (Services.ObjectTable.LocalPlayer.StatusFlags.HasFlag(StatusFlags.InCombat))
		{
			_timeLastInCombat = DateTimeOffset.Now.ToUnixTimeMilliseconds();
			return false;
		}

		if (!Services.ObjectTable.LocalPlayer.StatusFlags.HasFlag(StatusFlags.InCombat) && _overlayConfig.HideDelay > 0)
		{
			return DateTimeOffset.Now.ToUnixTimeMilliseconds() >= _timeLastInCombat + (_overlayConfig.HideDelay * 1000);
		}

		return true;
	}

	#endregion
}
