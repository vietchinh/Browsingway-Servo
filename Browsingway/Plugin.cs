using Dalamud.Bindings.ImGui;
using Dalamud.Game.Command;
using Dalamud.Plugin;
using System.Numerics;
using System.Reflection;

namespace Browsingway;

public class Plugin : IDalamudPlugin
{
	private const string _command = "/bw";
	// Always registered: while the official Browsingway is also loaded, it owns /bw.
	private const string _servoCommand = "/bws";
	private bool _ownsCommand;

	private readonly Dictionary<Guid, Overlay> _overlays = new();
	private readonly string _pluginConfigDir;
	private readonly string _pluginDir;

	private readonly ActHandler _actHandler;
	private readonly Settings _settings;
	private Services _services;

	public Plugin(IDalamudPluginInterface pluginInterface)
	{
		// init services
		_services = pluginInterface.Create<Services>()!;

		_pluginDir = pluginInterface.AssemblyLocation.DirectoryName ?? "";
		if (String.IsNullOrEmpty(_pluginDir))
		{
			throw new Exception("Could not determine plugin directory");
		}

		_pluginConfigDir = pluginInterface.GetPluginConfigDirectory();

		_actHandler = new ActHandler();

		// Spin up DX handling from the plugin interface
		DxHandler.Initialise(Services.PluginInterface);

		// Spin up WndProc hook
		WndProcHandler.Initialise(DxHandler.WindowHandle);
		WndProcHandler.WndProcMessage += OnWndProc;

		// Every overlay starts its own renderer process (Servo), so there is nothing to
		// download or boot globally any more.
		_settings = new Settings();
		_settings.OverlayAdded += OnOverlayAdded;
		_settings.OverlayNavigated += OnOverlayNavigated;
		_settings.OverlayDebugged += OnOverlayDebugged;
		_settings.OverlayRemoved += OnOverlayRemoved;
		_settings.OverlayZoomed += OnOverlayZoomed;
		_settings.OverlayMuted += OnOverlayMuted;
		_settings.OverlayUserCssChanged += OnUserCssChanged;
		_settings.OverlayFramerateChanged += OnOverlayFramerateChanged;
		_actHandler.AvailabilityChanged += OnActAvailabilityChanged;
		_settings.HydrateOverlays();

		// Hook up the main BW command
		_ownsCommand = Services.CommandManager.AddHandler(_command,
			new CommandInfo(HandleCommand) {HelpMessage = "Control Browsingway from the chat line! Type '/bw config' or open the settings for more info.", ShowInHelp = true});
		Services.CommandManager.AddHandler(_servoCommand,
			new CommandInfo(HandleCommand) {HelpMessage = "Same as /bw, for Browsingway (Servo).", ShowInHelp = true});

		// Hook up render hook
		pluginInterface.UiBuilder.Draw += Render;
	}

	// Required for LivePluginLoader support
	public string AssemblyLocation { get; } = Assembly.GetExecutingAssembly().Location;
	public string Name => "Browsingway (Servo)";

	public void Dispose()
	{
		Services.PluginInterface.UiBuilder.Draw -= Render;

		foreach (Overlay overlay in _overlays.Values) { overlay.Dispose(); }

		_overlays.Clear();

		_settings.Dispose();

		// Never remove /bw when another plugin (the official Browsingway) owns it.
		if (_ownsCommand) { Services.CommandManager.RemoveHandler(_command); }
		Services.CommandManager.RemoveHandler(_servoCommand);

		WndProcHandler.Shutdown();
		DxHandler.Shutdown();
	}

	private (bool, long) OnWndProc(WindowsMessage msg, ulong wParam, long lParam)
	{
		// Notify all the overlays of the wndproc, respond with the first capturing response (if any)
		// TODO: Yeah this ain't great but realistically only one will capture at any one time for now.
		IEnumerable<(bool, long)> responses = _overlays.Select(pair => pair.Value.WndProcMessage(msg, wParam, lParam));
		return responses.FirstOrDefault(pair => pair.Item1);
	}

	private void OnActAvailabilityChanged(object? sender, bool e)
	{
		_settings.OnActAvailabilityChanged(e);
	}

	private void OnOverlayAdded(object? sender, InlayConfiguration overlayConfig)
	{
		if (_overlays.ContainsKey(overlayConfig.Guid))
		{
			return;
		}

		Overlay overlay = new(overlayConfig, _pluginDir, _pluginConfigDir);
		_overlays.Add(overlayConfig.Guid, overlay);
	}

	private void OnOverlayNavigated(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.Navigate(config.Url);
	}

	private void OnOverlayDebugged(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.Debug();
	}

	private void OnOverlayRemoved(object? sender, InlayConfiguration config)
	{
		if (_overlays.Remove(config.Guid, out var overlay))
		{
			overlay.Dispose();
		}
	}

	private void OnOverlayZoomed(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.Zoom(config.Zoom);
	}

	private void OnOverlayMuted(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.Mute(config.Muted);
	}

	private void OnUserCssChanged(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.InjectUserCss(config.CustomCss);
	}

	private void OnOverlayFramerateChanged(object? sender, InlayConfiguration config)
	{
		if (_overlays.TryGetValue(config.Guid, out var overlay))
			overlay.Framerate(config.Framerate);
	}

	private void Render()
	{
		_settings.Render();

		ImGui.PushStyleVar(ImGuiStyleVar.WindowPadding, new Vector2(0, 0));

		_actHandler.Check();

		foreach (Overlay overlay in _overlays.Values) { overlay.Render(); }

		ImGui.PopStyleVar();
	}

	private void HandleCommand(string command, string rawArgs)
	{
		// Docs complain about perf of multiple splits.
		// I'm not convinced this is a sufficiently perf-critical path to care.
		string[] args = rawArgs.Split(null as char[], 2, StringSplitOptions.RemoveEmptyEntries);

		if (args.Length == 0)
		{
			Services.Chat.PrintError(
				"No subcommand specified. Valid subcommands are: config,overlay.");
			return;
		}

		string subcommandArgs = args.Length > 1 ? args[1] : "";

		switch (args[0])
		{
			case "config":
				_settings.HandleConfigCommand(subcommandArgs);
				break;
			case "inlay":
				_settings.HandleOverlayCommand(subcommandArgs);
				break;
			case "overlay":
				_settings.HandleOverlayCommand(subcommandArgs);
				break;
			default:
				Services.Chat.PrintError(
					$"Unknown subcommand '{args[0]}'. Valid subcommands are: config,overlay,inlay.");
				break;
		}
	}
}
