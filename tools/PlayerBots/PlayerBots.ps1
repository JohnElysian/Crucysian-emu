# Native host console for PlayerBots. The monitor supplies observations. Only a
# control request or the owner's own Setup action can change anything.
$ErrorActionPreference = 'Stop'
$project = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$ui = @{}
$state = @{
    Frame = $null; Connected = $false; Selected = 0; System = 0L; Watch = $null; Market = $false; MarketPage = 'Fills'; Summary = 'Wallet'
    Busy = $false; Request = $null; Feed = $null; Binding = $false; Visible = $false
    Simulation = $false; SimulationView = 'Finish'; LoadPeriod = 0
    Jobs = $false; Balances = $false; Progress = $false; Duty = -1
    Factory = $false; FactoryDetail = $false; FactoryFromJobs = $false; FactoryBook = $null
    ReadingAge = [Diagnostics.Stopwatch]::new()
    TargetEdit = $null; TargetPending = $null
}
$dash = [string][char]0x2014
$dot = '  ' + [char]0x00b7 + '  '

function Import-PlayerView {
    Add-Type -AssemblyName PresentationFramework, PresentationCore, WindowsBase, System.Web.Extensions
    if ('Crucysian.PlayerBots.Snapshot' -as [type]) { return }
    $references = @('System.dll', 'System.Core.dll', 'System.Xaml.dll', 'System.Web.Extensions.dll',
        [Windows.Data.IValueConverter].Assembly.Location, [Windows.UIElement].Assembly.Location, [Windows.DependencyObject].Assembly.Location)
    Add-Type -Path (Join-Path $PSScriptRoot 'Chart.cs') -ReferencedAssemblies $references
}

function Get-ManagerPath {
    # Same source/ready-made selection as scripts\program.bat find. The console
    # remains usable for opening Setup even before a manager has been installed.
    $fromSource = (Test-Path -LiteralPath (Join-Path $project 'crates\builder\Cargo.toml')) -or $env:CRUCYSIAN_FROM_SOURCE -eq '1'
    $folder = if ($fromSource) { 'target\release' } else { 'bin' }
    Join-Path $project "$folder\crucysian-pilots.exe"
}
function Format-Amount([double]$Amount) { [Crucysian.PlayerBots.Snapshot]::Money($Amount) }
function Format-TradeDetails($Record) {
    $totals = 'Confirmed market fills   ' + (Format-Amount $Record.trades)
    $fills = 'Purchases   ' + (Format-Amount $Record.purchases) + $dot + 'Sales   ' + (Format-Amount $Record.sold)
    $outside = 'Purchases from players outside this roster   ' + (Format-Amount $Record.external_buys)
    $totals, $fills, $outside -join [Environment]::NewLine
}
function Format-Compact([double]$Amount, [string]$Full) {
    if ($Full.Length -le 8) { return $Full }
    $culture = [Globalization.CultureInfo]::InvariantCulture
    if ([Math]::Abs($Amount) -ge 1e15) { return $Amount.ToString('0.##E+0', $culture) }
    foreach ($pair in @(@(1e12, 'T'), @(1e9, 'B'), @(1e6, 'M'), @(1e3, 'K'))) {
        if ([Math]::Abs($Amount) -ge $pair[0]) {
            return ($Amount / $pair[0]).ToString('0.##', $culture) + $pair[1]
        }
    }
    $Full
}
function Set-Amount($Label, [double]$Amount, [string]$Units) {
    $value = Format-Amount $Amount
    $Label.ToolTip = "$value $Units"
    $Label.Text = Format-Compact $Amount $value
}
function Set-WalletAmount($Label, $Amount, [string]$Caption) {
    if ($null -eq $Amount) {
        $Label.Text = $dash
        $Label.ToolTip = 'No wallet reading yet'
        return
    }
    $culture = [Globalization.CultureInfo]::InvariantCulture
    $full = if ($Amount -eq [Math]::Truncate($Amount)) { $Amount.ToString('N0', $culture) } else { $Amount.ToString('N2', $culture) }
    $Label.Text = if ($full.Length -le 11 -and $Label.Name.StartsWith('Pilot')) { $full } else { Format-Compact $Amount $full }
    $Label.ToolTip = $Caption + '   ' + $Amount.ToString('N2', $culture) + ' ISK'
}
function Format-Elapsed([long]$Seconds) {
    $span = [TimeSpan]::FromSeconds([Math]::Max(0L, $Seconds))
    if ($span.Days) { return '{0}d {1}h {2}m' -f $span.Days, $span.Hours, $span.Minutes }
    if ($span.Hours) { return '{0}h {1}m' -f $span.Hours, $span.Minutes }
    if ($span.Minutes) { return '{0}m {1}s' -f $span.Minutes, $span.Seconds }
    '{0}s' -f $span.Seconds
}
function Set-Notice([string]$Message, [string]$Color = '#A7C0D6') {
    $ui.Notice.Text = $Message
    $ui.Notice.ToolTip = $Message
    $ui.Notice.Foreground = $Color
}
function Set-Connection([string]$Text, [string]$Color) {
    $ui.Connection.Text = $Text
    $ui.Connection.Foreground = $Color
    $ui.Signal.Fill = $Color
}
function Set-PlayerLayout([double]$Width, [double]$Height) {
    if ($Width -lt 1 -or $Height -lt 1) { return }
    # At normal window sizes both columns and rows grow. Only a work area
    # smaller than the minimum layout needs the Viewbox's proportional fit.
    $scale = [Math]::Min(1.0, [Math]::Min($Width / 1080.0, $Height / 614.0))
    $ui.Surface.Width = $Width / $scale
    $ui.Surface.Height = $Height / $scale
}
function Test-PlayerMotion {
    [Windows.SystemParameters]::ClientAreaAnimation -and -not [Windows.SystemParameters]::IsRemoteSession -and
        -not [Windows.SystemParameters]::IsRemotelyControlled -and -not [Windows.SystemParameters]::IsSlowMachine
}
function Set-StarMotion([bool]$Visible) {
    $state.Motion = $Visible -and (Test-PlayerMotion)
    foreach ($target in $ui.Glimmer, $ui.Shimmer) {
        $target.BeginAnimation([Windows.UIElement]::OpacityProperty, $null)
        if (-not $state.Motion) { continue }
        $twinkle = New-Object Windows.Media.Animation.DoubleAnimation
        $twinkle.To = 0.08
        $twinkle.Duration = [Windows.Duration]::new([TimeSpan]::FromSeconds($(if ($target -eq $ui.Glimmer) { 2.1 } else { 3.2 })))
        $twinkle.AutoReverse = $true
        $twinkle.RepeatBehavior = [Windows.Media.Animation.RepeatBehavior]::Forever
        [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($twinkle, 15)
        $target.BeginAnimation([Windows.UIElement]::OpacityProperty, $twinkle)
    }
}

# A snapshot replaces the backing objects. Preserve the selected slot, the
# search text and the scroll position rather than returning to the first row.
function Set-ListItems($List, $Items, [switch]$Reset) {
    if (-not $Reset -and [object]::ReferenceEquals($List.ItemsSource, $Items)) { return }
    [void]$List.ApplyTemplate()
    $scroll = $List.Template.FindName('PART_ScrollViewer', $List)
    if (-not $scroll -and [Windows.Media.VisualTreeHelper]::GetChildrenCount($List) -gt 0) {
        $element = [Windows.Media.VisualTreeHelper]::GetChild($List, 0)
        if ($element -is [Windows.Controls.Border]) { $scroll = $element.Child }
    }
    if ($scroll -is [Windows.Controls.ScrollViewer]) { $offset = $scroll.VerticalOffset }
    $List.ItemsSource = $Items
    if ($scroll -is [Windows.Controls.ScrollViewer]) {
        if ($Reset) { $scroll.ScrollToTop() } else { $scroll.ScrollToVerticalOffset($offset) }
    }
}
# Following is a local map choice. The roster selection still determines
# which pilot the owner can inspect, pause, resume or recall.
function Update-MapFocus {
    $frame = $state.Frame
    $selected = if ($frame) { $frame.GetPilot($state.Selected) }
    $tracked = if ($state.Watch -and $frame) { $frame.GetPilot($state.Watch.Slot) }
    if ($state.Watch -and (-not $frame.running -or -not $frame.enabled -or $state.Watch.Run -ne $frame.started -or
            $null -eq $tracked -or $state.Watch.Character -ne $tracked.id)) {
        $state.Watch = $null
        $tracked = $null
        $ui.Atlas.Fit()
    }
    $current = $tracked -and $tracked.slot -eq $state.Selected
    $ui.FollowAction.Text = if ($current) { 'Unfollow' } else { 'Follow' }
    $ui.Follow.ToolTip = if ($current) { 'Stop following this pilot (Ctrl+L)' } else { 'Follow this pilot on the map (Ctrl+L)' }
    [Windows.Automation.AutomationProperties]::SetName($ui.Follow, $ui.Follow.ToolTip)
    $ui.Follow.IsEnabled = $state.Connected -and $frame.running -and $frame.enabled -and $frame.started -gt 0 -and
        ($current -or ($selected.id -gt 0 -and $selected.online))
    $ui.FollowChip.Visibility = if ($tracked -and $state.Connected) { 'Visible' } else { 'Collapsed' }
    $system = 0L
    if ($tracked) {
        if ($tracked.online -and $frame.SystemName($tracked.system_id)) { $system = $tracked.system_id }
        $ui.FollowText.Text = if ($system) { 'Following ' + $tracked.DisplayName } else { 'Waiting for ' + $tracked.DisplayName }
        $where = if ($system) { $tracked.Location } else { 'No current location reported' }
        $ui.FollowChip.ToolTip = $tracked.DisplayName + $dot + $where + [Environment]::NewLine + 'Stop following (Esc)'
    }
    $ui.Atlas.FollowSystem([bool]$tracked, $system)
    $highlight = if ($selected -and $selected.online) { $selected.system_id } else { $state.System }
    $ui.Atlas.FocusSystem($highlight)
}
function Stop-MapFollow([switch]$KeepView) {
    $state.Watch = $null
    if (-not $KeepView) { $ui.Atlas.Fit() }
    Update-MapFocus
}
function Switch-MapFollow {
    if (-not $ui.Follow.IsEnabled) { return }
    if ($state.Jobs) { Set-Jobs $false }
    if ($state.Simulation) { Set-Simulation $false }
    if ($state.Watch -and $state.Watch.Slot -eq $state.Selected) { Stop-MapFollow; return }
    $pilot = $state.Frame.GetPilot($state.Selected)
    $state.Watch = @{ Run = $state.Frame.started; Slot = $pilot.slot; Character = $pilot.id }
    # A filter locked to the old system would hide the selected pilot on a jump.
    if ($state.System) { $state.System = 0L; Update-Roster }
    else { Update-MapFocus }
}
function Invoke-MapShortcut([string]$Key, [string]$Modifiers) {
    if ($Key -eq 'Escape' -and $state.Factory) { Close-FactoryPage; return $true }
    if ($Key -eq 'Escape' -and $state.Jobs) { Set-Jobs $false; return $true }
    if ($Key -eq 'Escape' -and $state.Simulation) { Set-Simulation $false; return $true }
    if ($Key -eq 'Escape' -and $state.Watch) { Stop-MapFollow; return $true }
    if ($Key -eq 'L' -and $Modifiers -eq 'Control') {
        if ($ui.Follow.IsEnabled) { Switch-MapFollow }
        elseif ($state.Watch) { Stop-MapFollow }
        return $true
    }
    return $false
}
function Update-RecoveryClock {
    # One clock for the selected pilot. Read the current identity on each tick.
    $pilot = if ($state.Selected) { $state.Frame.GetPilot($state.Selected) }
    $show = ($pilot.HasChecks -or $pilot.patrol_resume_at -gt 0) -and $state.Frame.running -and $state.Frame.enabled
    $ui.RecoveryReport.Visibility = if ($show) { 'Visible' } else { 'Collapsed' }
    $ui.SafetyReport.Visibility = if ($show -or ($pilot.online -and $pilot.capsule)) { 'Visible' } else { 'Collapsed' }
    if (-not $show) {
        $ui.RecoveryTimer.Stop()
        $ui.RecoveryClock.Text = ''
        return
    }
    $age = [long][Math]::Floor($state.ReadingAge.Elapsed.TotalSeconds)
    $live = $state.Connected -and $pilot.online -and -not $pilot.paused -and $age -le 9
    $at = $state.Frame.time
    if ($live) { $at += $age }
    $check = $pilot.pvp_recheck_at - $at
    $loss = $pilot.recovery_until - $at
    $patrol = $pilot.patrol_resume_at - $at
    $parts = @(
        if ($pilot.checking_pvp) { 'Checking PvP' }
        elseif ($check -gt 0) { "PvP recheck ~$($check)s" }
        elseif ($pilot.pvp_recheck_at -gt 0) { 'PvP check due' }
        if ($loss -gt 0) { "Loss recovery ~$($loss)s" }
        elseif ($pilot.recovery_until -gt 0) { 'Recovery check due' }
        if (-not $pilot.HasChecks -and $patrol -gt 0) {
            'Other work' + $dot + 'Patrol break ~' + [Math]::Ceiling($patrol / 60) + ' min'
        } elseif (-not $pilot.HasChecks -and $pilot.patrol_resume_at -gt 0) { 'Patrol review due' }
    )
    $prefix = if (-not $live) { 'Last' + $dot }
    $ui.RecoveryClock.Text = $prefix + ($parts -join $dot)
    $ui.RecoveryClock.ToolTip = $ui.RecoveryClock.Text + [Environment]::NewLine +
        'PvP checks and recovery after losing a ship are separate. A station departure still requires confirmation.'
    if ($patrol -gt 0) {
        $ui.RecoveryClock.ToolTip += [Environment]::NewLine + 'PvP patrols resume in about ' +
            [Math]::Ceiling($patrol / 60) + ' min. A cleared pilot can work in the meantime.'
    }
    if ($live -and $state.Visible -and ($loss -gt 0 -or $check -gt 0 -or $patrol -gt 0)) {
        if (-not $ui.RecoveryTimer.IsEnabled) { $ui.RecoveryTimer.Start() }
    } else { $ui.RecoveryTimer.Stop() }
}
function Set-PilotEconomy($Pilot) {
    if ($Pilot.wallet_known -eq $false) {
        foreach ($label in $ui.PilotWallet,$ui.PilotEarned,$ui.PilotSpent) { Set-WalletAmount $label $null '' }
        $details = @($ui.PilotWallet.ToolTip)
    } else {
        Set-WalletAmount $ui.PilotWallet $Pilot.wallet 'Balance'
        $ui.PilotWallet.ToolTip = $Pilot.WalletHint
        Set-WalletAmount $ui.PilotEarned $Pilot.earned 'Observed increases this run'
        Set-WalletAmount $ui.PilotSpent $Pilot.spent 'Observed decreases this run'
        $details = @($ui.PilotWallet.ToolTip, $ui.PilotEarned.ToolTip, $ui.PilotSpent.ToolTip)
    }
    $details += (Format-TradeDetails $Pilot), ('Ore units mined   ' + (Format-Amount $Pilot.ore))
    $ui.PilotFactory.Visibility = if ($Pilot.factory) { 'Visible' } else { 'Collapsed' }
    if ($Pilot.factory) {
        $ui.PilotPhase.Text = $Pilot.factory.Stage
        $ui.PilotFactory.ToolTip = [Crucysian.PlayerBots.FactoryRow]::new($Pilot, $state.Frame.time).ToString()
        [Windows.Automation.AutomationProperties]::SetName($ui.PilotFactory, ('View factory report for ' + $Pilot.DisplayName + $dot + $Pilot.factory.Stage))
    }
    if ($null -ne $Pilot.loot_units -or $null -ne $Pilot.built_units) {
        $parts = @(foreach ($item in @('Buys','purchases'),@('Sales','sold'),@('Ore','ore'),@('Loot','loot_units'),@('Built','built_units')) {
            $amount = $Pilot.($item[1])
            if ($null -ne $amount) { $item[0] + ' ' + (Format-Compact $amount (Format-FleetNumber $amount)) }
        })
        $ui.PilotMarket.Text = $parts -join $dot
    } else {
        $ui.PilotMarket.Text = 'Buys ' + (Format-Amount $Pilot.purchases) + ' (' + (Format-Amount $Pilot.external_buys) +
            ' outside roster)' + $dot + 'Sales ' + (Format-Amount $Pilot.sold) + $dot + 'Ore mined ' + (Format-Amount $Pilot.ore)
    }
    if ($null -ne $Pilot.loot_units) { $details += 'Loot units recovered   ' + (Format-FleetNumber $Pilot.loot_units) }
    if ($null -ne $Pilot.npc_loot) { $details += Format-Loot $Pilot.npc_loot $Pilot.loot_listed $Pilot.loot_sold $Pilot.loot_gross_minor }
    if ($null -ne $Pilot.progress) {
        $details += 'Industry   ' + (Format-FleetNumber $Pilot.progress.industry) + $dot + 'Corporation Management   ' + (Format-FleetNumber $Pilot.progress.management)
        if ($Pilot.progress.corporation) { $details += 'Player corporation   ' + $Pilot.progress.corporation }
        if ($Pilot.progress.alliance) { $details += 'Alliance   ' + $Pilot.progress.alliance }
    }
    if ($null -ne $Pilot.jobs_delivered) { $details += 'Manufacturing jobs delivered   ' + (Format-FleetNumber $Pilot.jobs_delivered) }
    $ui.PilotMissions.Visibility = if ($Pilot.highest_mission -gt 0) { 'Visible' } else { 'Collapsed' }
    if ($Pilot.highest_mission -gt 0) {
        $summary = (Format-FleetNumber $Pilot.security_completed) + ' Security' + $dot + (Format-FleetNumber $Pilot.distribution_completed) + ' Distribution' + $dot + (Format-FleetNumber $Pilot.mission_lp) + ' LP'
        $ui.PilotPaid.Text = 'L' + $Pilot.highest_mission + $dot + $summary
        $ui.PilotMissions.ToolTip = 'Paid missions this run' + $dot + 'Highest level completed   ' + $Pilot.highest_mission + [Environment]::NewLine + $summary
        $details += $summary
    }
    if ($null -ne $Pilot.built_units) { $details += 'Units built and collected   ' + (Format-FleetNumber $Pilot.built_units) }
    if ($null -ne $Pilot.ship_losses) { $details += 'Ships lost   ' + (Format-FleetNumber $Pilot.ship_losses) }
    if ($Pilot.NewFills) { $details += $Pilot.MarketHint }
    $ui.PilotMarket.ToolTip = $details -join [Environment]::NewLine
    $ui.PilotFill.Background = $Pilot.FillSignal
}
function Set-MarketPage([string]$Name, [switch]$SelectOnly) {
    if ($Name -eq 'Prices' -and $null -eq $state.Frame.prices) { $Name = 'Fills' }
    if ($Name -eq 'Depth' -and $null -eq $state.Frame.board.depth) { $Name = 'Fills' }
    $state.MarketPage = $Name
    $ui.Prices.UnselectAll()
    $ui.Depth.UnselectAll()
    foreach ($tab in 'Fills','Prices','Orders','Stock','Depth') {
        $button = $ui[$tab+'Page']
        if ($tab -eq $Name) {
            $button.Background = '#19443F'
            $button.Foreground = '#9CFFEB'
            $button.BorderBrush = '#3B826F'
            [Windows.Automation.AutomationProperties]::SetItemStatus($button, 'Selected')
        } else {
            $button.Background = 'Transparent'
            $button.Foreground = '#A7C0D6'
            $button.BorderBrush = 'Transparent'
            [Windows.Automation.AutomationProperties]::SetItemStatus($button, '')
        }
    }
    if (-not $SelectOnly) { Set-PilotDetails -Reset }
}
function Set-PilotDetails([switch]$Reset) {
    $frame = $state.Frame
    if (-not $frame) { return }
    $pilot = $frame.GetPilot($state.Selected)
    $inCapsule = $pilot.online -and $pilot.capsule
    $ui.CapsuleReport.Visibility = if ($inCapsule) { 'Visible' } else { 'Collapsed' }
    Update-RecoveryClock
    if ($state.FactoryDetail -and $Reset) { Update-FactoryPanel }
    $showReceipts = $state.Market -and -not $pilot -and $frame.running -and $frame.enabled
    # A missing field means an older feed. An empty array is a supported
    # feed that hasn't seen two matching transactions yet.
    $ui.PricesPage.Visibility = if ($null -ne $frame.prices) { 'Visible' } else { 'Collapsed' }
    if ($null -eq $frame.prices) {
        if ($state.MarketPage -eq 'Prices') { Set-MarketPage 'Fills' -SelectOnly }
        if ($null -ne $ui.Prices.ItemsSource) { $ui.Prices.ItemsSource = $null }
    }
    $showPrices = $showReceipts -and $state.MarketPage -eq 'Prices'
    $ui.DepthPage.Visibility = if ($null -ne $frame.board.depth) { 'Visible' } else { 'Collapsed' }
    if ($null -eq $frame.board.depth) {
        if ($state.MarketPage -eq 'Depth') { Set-MarketPage 'Fills' -SelectOnly }
        if ($null -ne $ui.Depth.ItemsSource) { $ui.Depth.ItemsSource = $null }
    }
    $showDepth = $showReceipts -and $state.MarketPage -eq 'Depth'
    $ui.MarketToggle.IsEnabled = $frame.running -and $frame.enabled
    $ui.ActivityTitle.Visibility = if ($showReceipts) { 'Collapsed' } else { 'Visible' }
    $ui.MarketLabel.Text = if ($showReceipts) { 'Activity' } else { 'Market' }
    $ui.MarketSummary.Visibility = if ($showReceipts) { 'Visible' } else { 'Collapsed' }
    $ui.MarketPages.Visibility = $ui.MarketSummary.Visibility
    $ui.Receipts.Visibility = if ($showReceipts -and -not $showPrices -and -not $showDepth) { 'Visible' } else { 'Collapsed' }
    $ui.Depth.Visibility = if ($showDepth) { 'Visible' } else { 'Collapsed' }
    $ui.Prices.Visibility = if ($showPrices) { 'Visible' } else { 'Collapsed' }
    $ui.Events.Visibility = if ($showReceipts) { 'Collapsed' } else { 'Visible' }
    $ui.MarketToggle.ToolTip = if ($showReceipts) { 'Return to all activity' } else { 'See confirmed trades, orders and hangars' }
    if ($pilot) {
        $ui.EventHeader.Visibility = 'Collapsed'
        $ui.Details.Visibility = 'Visible'
        $ui.PilotName.Text = $pilot.DisplayName
        $ui.PilotName.ToolTip = $pilot.DisplayName
        $ui.PilotIdentity.Text = (@("Slot $($pilot.slot)", $pilot.RoleSummary, $pilot.Location, $pilot.ship) | Where-Object { $_ }) -join $dot
        $ui.PilotIdentity.ToolTip = $ui.PilotIdentity.Text
        $ui.PilotState.Text = $pilot.StatusLine
        if ($inCapsule) {
            # The manager can report a shortfall, a boarding retry or travel.
            # Show its observation without inferring a cause from the wallet.
            $ui.CapsuleActivity.Text = if ($pilot.activity) { $pilot.activity } else { 'No activity reported' }
        } elseif ($pilot.activity -and $pilot.activity -ne $pilot.State) { $ui.PilotState.Text += $dot + $pilot.activity }
        $ui.PilotState.ToolTip = $ui.PilotState.Text
        Set-PilotEconomy $pilot
        $items = $pilot.history
        $ui.NoEvents.Text = 'No history reported for this pilot'
    } elseif ($showReceipts) {
        $ui.PilotFill.Background = $null
        $ui.EventHeader.Visibility = 'Visible'
        $ui.Details.Visibility = 'Collapsed'
        switch ($state.MarketPage) {
            'Depth' {
                $items = $frame.board.depth
                $ui.NoEvents.Text = 'Waiting for pilots to check their orders'
                $ui.MarketSummary.Text = 'Units across stations' + $dot + 'Last 10 min'
                $ui.MarketSummary.ToolTip = 'Most listed items by order count. Green shows units pilots want and purple shows units they offer. Select a row for the best observed prices and their stations. Orders may have changed.'
            }
            'Prices' {
                $items = $frame.prices
                $ui.NoEvents.Text = 'Two buys or two sales of the same item' + [Environment]::NewLine + 'at one station will start a price chart.'
                $ui.MarketSummary.Text = if ($items.Length) { 'First to latest fill' + $dot + 'Select for details' }
                    else { 'Waiting for matching fills' }
                $ui.MarketSummary.ToolTip = 'Each line follows up to 24 fills in order at one station. Select a row for volume and range. The dotted line marks the first price.'
            }
            'Orders' {
                $items = $frame.board.offers
                $ui.NoEvents.Text = 'No recent open orders'
                $ui.MarketSummary.Text = (Format-Amount $frame.open_orders) + ' open' + $dot + 'Last check shown'
                $ui.MarketSummary.ToolTip = 'Up to 128 recently checked buy and sell orders. Hover for the station. Orders can change between checks.'
            }
            'Stock' {
                $items = $frame.board.stock
                $ui.NoEvents.Text = 'No ore or minerals seen in hangars yet'
                $ui.MarketSummary.Text = 'Last 30 min' + $dot + 'Hover for station'
                $ui.MarketSummary.ToolTip = 'Largest stacks of ore and minerals seen at recent visits. These are possessions, separate from market orders. Place a buy order at a station to attract sellers.'
            }
            default {
                $items = $frame.market
                $ui.NoEvents.Text = 'Waiting for a confirmed trade'
                $ui.MarketSummary.Text = (Format-Amount $frame.open_orders) + ' open orders' + $dot + 'Unit price in ISK'
                $ui.MarketSummary.ToolTip = 'Latest 128 pilot receipts. Price changes compare the same item, station and side. Both pilots can receive a receipt for one trade.'
            }
        }
    } else {
        $ui.PilotFill.Background = $null
        $ui.EventHeader.Visibility = 'Visible'
        $ui.Details.Visibility = 'Collapsed'
        $items = $frame.events
        $ui.NoEvents.Text = 'No events reported yet'
    }
    if ($showDepth) {
        $selectedType = $ui.Depth.SelectedItem.ty
        Set-ListItems $ui.Depth $items -Reset:$Reset
        if ($selectedType -and -not $Reset -and -not $ui.Depth.SelectedItem) {
            foreach ($line in $items) {
                if ($line.ty -eq $selectedType) { $ui.Depth.SelectedItem = $line; break }
            }
        }
    } elseif ($showPrices) {
        # A series aggregates many pilots. It has no pilot slot. Keep the
        # same market expanded if new trades reorder the lines.
        $expanded = $ui.Prices.SelectedItem
        if ($Reset -or $null -eq $ui.Prices.ItemsSource) {
            Set-ListItems $ui.Prices ([Crucysian.PlayerBots.PriceRows]::new($items)) -Reset:$Reset
        } else { $ui.Prices.ItemsSource.Apply($items) }
        if ($expanded -and -not $ui.Prices.SelectedItem) {
            foreach ($series in $items) {
                if ($series.SameMarket($expanded)) { $ui.Prices.SelectedItem = $series; break }
            }
        }
    } elseif ($showReceipts) { Set-ListItems $ui.Receipts $items -Reset:$Reset }
    else { Set-ListItems $ui.Events $items -Reset:$Reset }
    $ui.NoEvents.Visibility = if ($items.Count) { 'Collapsed' } else { 'Visible' }
    Update-MapFocus
    Update-Commands
}
function Update-CapsuleFilter {
    $frame = $state.Frame
    $button = $ui.CapsuleFilter
    if (-not $frame.running -or -not $frame.enabled -or $null -eq $frame.capsules) {
        $button.Visibility = 'Collapsed'
        return
    }
    $button.Visibility = 'Visible'
    $selected = $ui.Filter.SelectedItem -eq $ui.CapsuleOption
    $button.Tag = if (-not $state.Connected) { 'Quiet' } elseif ($selected) { 'Selected' }
        elseif ($frame.capsules) { 'Occupied' } else { 'Quiet' }
    $ui.CapsuleAction.Data = if ($selected) { 'M0,0 L8,8 M8,0 L0,8' } else { 'M1,0 L5,4 1,8' }
    $ui.CapsuleTotal.Text = if ($frame.capsules -eq 1) { '1 in a capsule' }
        else { (Format-Amount $frame.capsules) + ' in capsules' }
    $ui.CapsuleSummary.Text = if (-not $state.Connected) { 'Last reading' }
        elseif ($frame.capsules -and $frame.ReportedCapsules -eq $frame.capsules) {
            (Format-Amount $frame.IdleCapsules) + ' idle' + $dot + (Format-Amount $frame.PausedCapsules) + ' paused'
        } else { 'Online pilots' }
    $action = if ($selected) { 'Show all pilots' } else { 'Show online pilots in capsules' }
    $button.ToolTip = $action + ' and clear other filters.' + [Environment]::NewLine +
        'Select a pilot to see their latest activity. Idle excludes paused and recalling pilots.'
    [Windows.Automation.AutomationProperties]::SetName($button, ($ui.CapsuleTotal.Text + $dot + $ui.CapsuleSummary.Text + $dot + $action))
}
function Update-Roster([switch]$Reset) {
    $ui.SearchHint.Visibility = if ($ui.Search.Text) { 'Collapsed' } else { 'Visible' }
    if ($state.Binding -or -not $state.Frame) { return }
    $state.Binding = $true
    try {
        $frame = $state.Frame
        $ui.FactoryOption.Visibility = if ($frame.HasFactory) { 'Visible' } else { 'Collapsed' }
        $ui.RecoveryOption.Visibility = if ($frame.HasRecovery) { 'Visible' } else { 'Collapsed' }
        $ui.ListedOption.Visibility = $ui.SoldOption.Visibility = if ($null -ne $frame.NpcLoot) { 'Visible' } else { 'Collapsed' }
        $ui.SecurityOption.Visibility = $ui.DistributionOption.Visibility = $ui.MissionsOption.Visibility = if ($null -ne $frame.SecurityPaid) { 'Visible' } else { 'Collapsed' }
        if ($ui.Filter.SelectedItem.Visibility -eq 'Collapsed') { $ui.Filter.SelectedIndex = 0 }
        $filter = [string]$ui.Filter.SelectedItem.Content
        Update-CapsuleFilter
        $systemName = $frame.SystemName($state.System)
        if (-not $systemName) { $state.System = 0L }
        $ui.SystemFilterName.Text = $systemName
        $ui.FilterSystem.ToolTip = $systemName + $dot + 'Show all systems'
        $ui.FilterSystem.Visibility = if ($state.System) { 'Visible' } else { 'Collapsed' }
        if ($state.Progress) { $rows = $frame.FilterProgress($ui.Search.Text, $filter, $state.System, $state.Duty) }
        elseif ($state.Balances) { $rows = $frame.FilterBalance($ui.Search.Text, $filter, $state.System, $state.Duty) }
        else { $rows = $frame.FilterDuty($ui.Search.Text, $filter, $state.System, $state.Duty) }
        $total = $frame.pilots.Length
        $ui.RosterCount.Text = if ($rows.Length -eq $total) { Format-Amount $total }
            else { (Format-Amount $rows.Length) + ' of ' + (Format-Amount $total) }
        $prior = $state.Selected
        $roster = $ui.Roster.ItemsSource
        if ($Reset -or $null -eq $roster -or -not $roster.ApplyDelta($frame, $rows)) {
            Set-ListItems $ui.Roster ([Crucysian.PlayerBots.Roster]::new($rows, $frame.revision)) -Reset:$Reset
        }
        $pilot = $frame.GetPilot($state.Selected)
        $index = if ($pilot) { [Array]::IndexOf($rows, $pilot) } else { -1 }
        if ($index -lt 0) { $state.Selected = 0 }
        if ($ui.Roster.SelectedIndex -ne $index) { $ui.Roster.SelectedIndex = $index }
        $ui.NoRoster.Visibility = if ($rows.Length) { 'Collapsed' } else { 'Visible' }
        $filtered = $state.Duty -ge 0 -or $state.System -ne 0 -or $ui.Search.Text -or $ui.Filter.SelectedIndex -gt 0
        $ui.NoRosterText.Text = if ($filtered) { 'No pilots match these filters' } else { 'No pilots reported yet' }
        $ui.ClearFilters.Visibility = if ($filtered) { 'Visible' } else { 'Collapsed' }
        Set-PilotDetails -Reset:($prior -ne $state.Selected)
    } finally { $state.Binding = $false }
}
function Reset-Roster([int]$Slot = 0, [switch]$Capsules) {
    if ($state.Duty -ge 0) { $state.Duty = -1; Update-Jobs }
    $state.Binding = $true
    try {
        $ui.Search.Clear()
        if ($Capsules) { $ui.Filter.SelectedItem = $ui.CapsuleOption } else { $ui.Filter.SelectedIndex = 0 }
        $state.System = 0L
        $state.Selected = $Slot
    } finally { $state.Binding = $false }
    Update-Roster -Reset
    if ($ui.Roster.SelectedItem) { $ui.Roster.ScrollIntoView($ui.Roster.SelectedItem) }
}
function Set-SystemFilter([long]$SystemId) {
    if ($state.Watch) { Stop-MapFollow }
    $state.System = if ($SystemId -eq $state.System) { 0L } else { $SystemId }
    Update-Roster -Reset
}

# A target belongs to one manual run. It is independent of roster slots,
# pilot selection, individual recalls and the settings used at next startup.
function Test-TargetReady {
    $frame = $state.Frame
    $group = $state.Request -and $state.Request.Slot -eq 0 -and $state.Request.Action -in 'pause','resume','recall'
    $state.Connected -and $state.Feed -and $frame.HasManualTarget -and -not $frame.paused -and
        -not $group -and -not $state.Busy -and -not $state.TargetPending -and $frame.manual_min -lt $frame.manual_max
}
function Test-TargetDraft {
    $edit = $state.TargetEdit
    $frame = $state.Frame
    $edit -and (Test-TargetReady) -and $frame.started -eq $edit.Run -and $frame.target -eq $edit.Expected -and
        $frame.manual_min -eq $edit.Minimum -and $frame.manual_max -eq $edit.Maximum -and
        [object]::ReferenceEquals($state.Feed, $edit.Feed)
}
function Close-TargetEditor {
    if (-not $state.TargetEdit) { return }
    $focus = $ui.TargetEditor.IsKeyboardFocusWithin
    $state.TargetEdit = $null
    $ui.TargetApply.IsEnabled = $false
    $ui.TargetEditor.Visibility = 'Collapsed'
    $ui.PopulationStats.Visibility = 'Visible'
    $ui.TargetInput.Clear()
    if ($focus -and $ui.TargetToggle.IsEnabled) { [void]$ui.TargetToggle.Focus() }
}
function Update-TargetPreview {
    if (-not $state.TargetEdit) { return }
    if (-not (Test-TargetDraft)) {
        Close-TargetEditor
        if (Test-TargetReady) { Set-Notice 'The population settings changed. Check the live target before editing again.' '#FFCB88' }
        return
    }
    $frame = $state.Frame
    $value = $frame.ReadTarget($ui.TargetInput.Text)
    $valid = $null -ne $value
    $ui.TargetOnline.Text = (Format-Amount $frame.online) + ' online'
    $ui.TargetApply.IsEnabled = $valid -and $value -ne $frame.target
    $ui.TargetLess.IsEnabled = $valid -and $value -gt $frame.manual_min
    $ui.TargetMore.IsEnabled = $valid -and $value -lt $frame.manual_max
    $ui.TargetPreview.Foreground = if ($valid) { '#DEEDF8' } else { '#FFD091' }
    $ui.TargetPreview.Text = if (-not $valid) {
        'Enter a whole number from ' + (Format-Amount $frame.manual_min) + ' to ' + (Format-Amount $frame.manual_max) + '.'
    } elseif ($value -eq $frame.target) {
        'Choose a new target. Your Setup settings stay unchanged.'
    } elseif ($value -lt $frame.online) {
        $excess = Format-Amount ($frame.online - $value)
        if ($frame.PausedCount -or $frame.RecallingCount) { "$excess above target. Held pilots may stay online until resumed." }
        else { "$excess above target. Pilots dock and sign out in stages." }
    } elseif ($value -gt $frame.online) {
        $joining = $value - $frame.online
        'Up to ' + (Format-Amount $joining) + $(if ($joining -eq 1) { ' more pilot can join.' } else { ' more pilots can join in stages.' })
    } else { 'Set the target to the number of pilots currently online.' }
    $tip = $ui.TargetPreview.Text + [Environment]::NewLine +
        'Only this run changes. Paused or recalled pilots stay under your control.'
    $ui.TargetApply.ToolTip = $ui.TargetPreview.ToolTip = $tip
    [Windows.Automation.AutomationProperties]::SetHelpText($ui.TargetInput, $ui.TargetRange.Text + $dot + $tip)
    [Windows.Automation.AutomationProperties]::SetHelpText($ui.TargetApply, $tip)
}
function Open-TargetEditor {
    if ($state.TargetEdit -or -not (Test-TargetReady)) { return }
    $frame = $state.Frame
    $step = if ($frame.manual_max -ge 1000) { 100 } elseif ($frame.manual_max -ge 100) { 10 } else { 1 }
    $state.TargetEdit = @{ Run = $frame.started; Expected = $frame.target; Feed = $state.Feed
        Minimum = $frame.manual_min; Maximum = $frame.manual_max; Step = $step }
    $ui.TargetRange.Text = (Format-Amount $frame.manual_min) + [char]0x2013 + (Format-Amount $frame.manual_max) + $dot + 'This run only'
    $ui.TargetLess.Content = [string][char]0x2212 + $step
    $ui.TargetMore.Content = '+' + $step
    [Windows.Automation.AutomationProperties]::SetName($ui.TargetLess, "Lower target by $step")
    [Windows.Automation.AutomationProperties]::SetName($ui.TargetMore, "Raise target by $step")
    $ui.PopulationStats.Visibility = 'Collapsed'
    $ui.TargetEditor.Visibility = 'Visible'
    $ui.TargetInput.Text = $frame.target.ToString([Globalization.CultureInfo]::InvariantCulture)
    [void]$ui.TargetInput.Focus()
    $ui.TargetInput.SelectAll()
}
function Step-Target([int]$Change) {
    if (-not (Test-TargetDraft)) { Close-TargetEditor; return }
    $value = $state.Frame.ReadTarget($ui.TargetInput.Text)
    if ($null -eq $value) { return }
    $next = [Math]::Min($state.TargetEdit.Maximum, [Math]::Max($state.TargetEdit.Minimum, $value + $Change))
    $ui.TargetInput.Text = $next.ToString([Globalization.CultureInfo]::InvariantCulture)
    $ui.TargetInput.SelectAll()
}
function Update-TargetControl {
    $frame = $state.Frame
    $show = $frame.HasManualTarget
    $pending = $state.TargetPending
    $ui.TargetToggle.Visibility = if ($show) { 'Visible' } else { 'Collapsed' }
    $ui.TargetToggle.IsEnabled = Test-TargetReady
    $ui.TargetAction.Text = if ($pending) { 'Checking' } else { 'Set target' }
    $over = $show -and $state.Connected -and $frame.online -gt $frame.target
    $ui.PopulationLabel.Text = if ($over) { (Format-Amount ($frame.online - $frame.target)) + ' ABOVE TARGET' } else { 'PILOTS ONLINE' }
    $ui.PopulationLabel.Foreground = if ($over) { '#FFCA86' } else { '#B3CBDE' }
    $ui.Target.Foreground = if ($over) { '#FFCA86' } else { '#8CA8C3' }
    $ui.Target.ToolTip = if ($over) {
        'Pilots dock and sign out gradually. Paused or recalled pilots may stay online until you resume them.'
    } else { 'Target population' }
    $ui.TargetToggle.ToolTip = if (-not $state.Connected) { 'Reconnect to adjust the live target.' }
        elseif ($frame.paused) { 'Resume the population before changing the target.' }
        elseif ($pending) { 'Waiting for the manager to confirm ' + (Format-Amount $pending.Count) + ' pilots.' }
        elseif ($show -and $frame.manual_min -eq $frame.manual_max) { 'Only one population size is available.' }
        elseif (-not $ui.TargetToggle.IsEnabled) { 'Waiting for the current request.' }
        else { 'Change the target for this run only. Setup stays unchanged.' }
    [Windows.Automation.AutomationProperties]::SetName($ui.TargetToggle, $ui.TargetAction.Text + $dot + $ui.Online.Text + ' online, target ' + $frame.target)
    if ($state.TargetEdit) { Update-TargetPreview }
}
function Update-TargetReceipt {
    $request = $state.TargetPending
    if (-not $request -or -not $request.Submitted) { return }
    $frame = $state.Frame
    $color = '#FFCB88'
    $message = if (-not $frame.HasManualTarget -or $frame.started -ne $request.Run) {
        'The run changed. Check the current target.'
    } elseif ($frame.time -gt $request.After -and $frame.target -eq $request.Count) {
        $color = '#7DE8D9'
        'Target for this run set to ' + (Format-Amount $request.Count) + '.'
    } elseif ($frame.target -ne $request.Expected -and $frame.target -ne $request.Count) {
        'The target changed elsewhere. Showing the latest reading.'
    } elseif ($frame.time - $request.After -ge 15) {
        'The manager has not confirmed the target. Check the latest reading.'
    } else {
        if (-not $state.Request) { Set-Notice $ui.TargetToggle.ToolTip '#9ACFFF' }
        return
    }
    $state.TargetPending = $null
    if (-not $state.Request) { Set-Notice $message $color }
}
function Complete-Target([bool]$Submitted) {
    if (-not $state.TargetPending) { return }
    $state.Busy = $false
    if ($Submitted) {
        $state.TargetPending.Submitted = $true
        Update-TargetReceipt
    } else {
        $state.TargetPending = $null
        Set-Notice 'The change was not confirmed. Check the latest target before trying again.' '#FFCB88'
    }
    Update-Commands
}
function Submit-Target {
    if (-not (Test-TargetDraft)) { Close-TargetEditor; return }
    $frame = $state.Frame
    $count = $frame.ReadTarget($ui.TargetInput.Text)
    if ($null -eq $count -or $count -eq $frame.target) { return }
    $state.TargetPending = @{ Count = $count; Expected = $frame.target; Run = $frame.started; After = $frame.time; Submitted = $false }
    $state.Busy = $true
    Close-TargetEditor
    Update-Commands
    Set-Notice 'Sending the new target to the pilot manager...'
    try { $state.Feed.Admit($frame, $count, [Action[bool]]{ param($ok) Complete-Target $ok }) }
    catch { Complete-Target $false }
}

# The control process only acknowledges submission. A later observation is
# needed to label a pause, resume, recall or spending stop as completed.
function Test-Pending([string]$Action, [int]$Slot) {
    $state.Request -and $state.Request.Action -eq $Action -and $state.Request.Slot -eq $Slot
}
function Update-Commands {
    $frame = $state.Frame
    Update-TargetControl
    $allowed = $state.Connected -and $frame.running -and $frame.enabled -and -not $state.Busy
    $resume = $frame.paused -or $frame.AllHeld -or ($frame.PausedCount -gt 0 -and $frame.PausedCount -eq $frame.pilots.Length)
    $ui.PauseLabel.Text = if ($resume) { 'Resume all' } else { 'Pause all' }
    $ui.PauseAll.ToolTip = if ($resume) { 'Resume every pilot and cancel all recalls. Stop paid AI stays in effect until restart.' }
        else { 'Pause every pilot in place. This cancels individual recalls.' }
    [Windows.Automation.AutomationProperties]::SetName($ui.PauseAll, $ui.PauseLabel.Text)
    $ui.PauseIcon.Data = if ($resume) { 'M0,0 L9,5.5 0,11Z' } else { 'M0,0 H3 V11 H0Z M6,0 H9 V11 H6Z' }
    $state.GroupAction = if ($resume) { 'resume' } else { 'pause' }
    $ui.PauseAll.IsEnabled = $allowed -and -not (Test-Pending $state.GroupAction 0)
    $returning = $frame.RecallingCount - $frame.OfflineRecalls
    $ui.RecallAll.IsEnabled = $allowed -and $frame.online -gt ($frame.HeldCount + $returning) -and -not (Test-Pending 'recall' 0)
    $ui.StopAI.IsEnabled = $allowed -and $frame.ai -and -not $frame.ai_paused -and -not (Test-Pending 'stop-ai' 0)
    $pilot = if ($frame) { $frame.GetPilot($state.Selected) }
    $state.PersonAction = if ($pilot.paused -or $pilot.recalling) { 'resume' } else { 'pause' }
    $ui.Pause.Content = if ($state.PersonAction -eq 'pause') { 'Pause' } else { 'Resume' }
    $ui.Pause.ToolTip = if ($pilot.recalling) { 'Cancel the recall and resume this pilot.' }
        elseif ($pilot.paused) { 'Resume this pilot only.' } else { 'Pause this pilot in place.' }
    $ui.Pause.IsEnabled = $allowed -and $null -ne $pilot -and -not (Test-Pending $state.PersonAction $state.Selected)
    $ui.Recall.IsEnabled = $allowed -and $pilot.online -and -not $pilot.recalling -and -not ($pilot.docked -and $pilot.paused) -and -not (Test-Pending 'recall' $state.Selected)
}
function Show-RecallNotice {
    $frame = $state.Frame
    $returning = $frame.RecallingCount - $frame.OfflineRecalls
    $parts = @(
        if ($returning) { (Format-Amount $returning) + ' returning' }
        if ($frame.OfflineRecalls) { (Format-Amount $frame.OfflineRecalls) + ' offline with recall pending' }
        if ($frame.HeldCount) { (Format-Amount $frame.HeldCount) + ' docked and paused' }
    )
    Set-Notice ($parts -join $dot) $(if ($frame.OfflineRecalls) { '#FFCB88' } else { '#93C7FF' })
}
function Update-Receipt {
    $request = $state.Request
    $frame = $state.Frame
    if (-not $request) {
        if ($frame.RecallingCount) { Show-RecallNotice }
        elseif ($frame.paused -and $frame.PausedCount -lt $frame.pilots.Length) {
            Set-Notice ((Format-Amount $frame.PausedCount) + ' paused' + $dot + 'Individually resumed pilots can work. New arrivals stay paused.')
        } elseif ($frame.AllHeld) { Set-Notice 'Online pilots are docked and paused.' }
        elseif ($frame.paused) { Set-Notice 'Paused by owner' }
        elseif ($frame.message -eq 'Paused by owner') { Set-Notice 'Waiting for the next host reading' }
        else { Set-Notice $frame.message }
        return
    }
    if ($state.Busy -or $frame.time -le $request.After) { return }
    $pilot = $frame.GetPilot($request.Slot)
    $confirmed = $false
    $underway = $false
    switch ($request.Action) {
        'pause' { $confirmed = if ($request.Slot) { $pilot.paused } else { $frame.paused -and $frame.PausedCount -eq $frame.pilots.Length } }
        'resume' {
            $confirmed = if ($request.Slot) { $null -ne $pilot -and -not $pilot.paused -and -not $pilot.recalling }
                else { -not $frame.paused -and -not $frame.RecallingCount -and -not $frame.PausedCount }
        }
        'recall' {
            $confirmed = if ($request.Slot) { $pilot.online -and $pilot.paused -and $pilot.docked -and -not $pilot.recalling }
                else { $frame.paused -and $frame.AllHeld }
            $underway = if ($request.Slot) { $pilot.recalling } else { $frame.RecallingCount -gt 0 }
        }
        'stop-ai' { $confirmed = $frame.ai_paused -or -not $frame.ai }
    }
    if (-not $frame.running -or $frame.started -ne $request.Run) {
        Set-Notice 'The run changed before the request could be confirmed.' '#FFCB88'
    } elseif ($confirmed) {
        Set-Notice $request.Done '#7DE8D9'
    } elseif ($underway) {
        Show-RecallNotice
        return
    } elseif ($frame.time - $request.After -lt 15) { return }
    else { Set-Notice 'Request sent. The pilot manager has not confirmed the change.' '#FFCB88' }
    $state.Request = $null
}
function Complete-Control([bool]$Submitted) {
    $state.Busy = $false
    if ($Submitted -and $state.Request) {
        Set-Notice 'Request sent. Waiting for confirmation from the pilot manager.' '#9ACFFF'
    } else {
        $state.Request = $null
        Set-Notice 'Could not confirm submission. Check the latest activity before trying again.' '#FFCB88'
    }
    Update-Commands
}
function Send-Control([string]$Action, [int]$Slot = 0) {
    if (-not $state.Connected -or -not $state.Frame.enabled -or -not $state.Frame.running -or $state.Busy -or (Test-Pending $Action $Slot)) { return }
    if ($Slot -ne 0 -and -not $state.Frame.GetPilot($Slot)) { return }
    $done = switch ($Action) {
        'stop-ai' { 'Paid calls have stopped until the manager restarts.' }
        'recall' { if ($Slot) { 'Pilot docked and paused.' } else { 'Online pilots are docked and paused.' } }
        'pause' { if ($Slot) { 'Pilot paused.' } else { 'Population paused.' } }
        'resume' { if ($Slot) { 'Pilot resumed.' } else { 'Population resumed.' } }
    }
    $state.Request = @{ Action = $Action; Slot = $Slot; Done = $done; After = $state.Frame.time; Run = $state.Frame.started }
    $state.Busy = $true
    Update-Commands
    Set-Notice 'Sending request to the pilot manager...'
    try { $state.Feed.Control($Action, $Slot, [Action[bool]]{ param($ok) Complete-Control $ok }) }
    catch { Complete-Control $false }
}

function Set-EmptyView([string]$Title, [string]$Body, [bool]$Setup) {
    $ui.Population.Visibility = 'Collapsed'
    $ui.Legend.Visibility = 'Collapsed'
    $ui.FitMap.Visibility = 'Collapsed'
    $ui.AtlasEmpty.Visibility = 'Collapsed'
    $ui.Unavailable.Visibility = 'Visible'
    $ui.PreparationTrack.Visibility = 'Collapsed'
    $ui.EmptyAction.Visibility = 'Visible'
    $ui.EmptyHeading.Text = $Title
    $ui.EmptyBody.Text = $Body
    $state.OfferSetup = $Setup
    $ui.EmptyAction.Content = if ($Setup) { 'Open Setup' } else { 'Refresh' }
    $ui.Atlas.Update($null)
    $ui.Trace.Reset()
    $ui.TraceHint.Text = 'A chart appears after two live readings.'
    foreach ($label in $ui.Net, $ui.Spent, $ui.Earned, $ui.Trades, $ui.Ore) { $label.Text = $dash; $label.ToolTip = $null }
    $ui.Uptime.Text = 'No active run'
    $ui.Performance.Text = ''
    $ui.Performance.ToolTip = $null
    $ui.Performance.Focusable = $false
    Update-Commands
}
function Show-LastReading {
    $state.Connected = $false
    Update-RecoveryClock
    if ($state.TargetPending -and -not $state.TargetPending.Submitted) { $state.Busy = $false }
    $state.TargetPending = $null
    Update-TargetControl
    Update-SummaryPanels
    Update-CapsuleFilter
    if ($state.Frame) { $state.Frame.StopSignal() }
    $ui.FillHint.Visibility = 'Collapsed'
    if (-not $state.Frame.running) { return }
    $clock = [Crucysian.PlayerBots.Snapshot]::Clock($state.Frame.time)
    $ui.Updated.Text = 'Last reading ' + $clock
    Update-PerformanceTip
    $ui.Uptime.Text = $ui.Updated.Text
    $ui.Uptime.Foreground = '#FFC785'
    if ($state.Frame.ai) {
        $ui.AIStatus.Text = 'Last AI reading ' + $clock
        $ui.AICost.Text = $ui.AICost.Text -replace ' today$', ''
    }
}
function Set-MonitorFailure([string]$Reason, [switch]$Missing) {
    Show-LastReading
    Set-StarMotion $false
    Stop-MapFollow
    Set-Connection 'Disconnected' '#FFC785'
    if ($state.Frame.running) {
        Set-Notice "$Reason Showing the last reading. Refresh to reconnect." '#FFC785'
    } else {
        $title = if ($Missing) { 'Pilot manager unavailable' } else { 'Monitor disconnected' }
        Set-EmptyView $title $Reason $Missing
        $ui.NoRosterText.Text = 'The roster is unavailable'
        Set-Notice $Reason '#FFC785'
    }
    Update-Commands
}
function Show-CapacityRecord([string]$Name, $Record) {
    $card = $ui[$Name + 'Card']
    $total = $ui[$Name + 'Total']
    $active = $ui[$Name + 'Active']
    $load = $ui[$Name + 'Load']
    if (-not $Record) {
        $total.Text = $dash
        $active.Text = 'Not measured yet'
        $load.Text = ''
        $card.ToolTip = 'Choose this mode in Setup. Keep enough pilots active for four minutes to record a result.'
        return
    }
    $total.Text = Format-Amount $Record.online
    $active.Text = (Format-Amount $Record.active) + ' active' + $dot + (Format-Amount $Record.systems) + ' systems'
    $p99 = if ($Record.p99_ms -gt 0) { (Format-Amount $Record.p99_ms) + ' ms' } else { $dash }
    $load.Text = ('CPU {0}%{1}p99 {2}' -f $Record.busy, $dot, $p99)
    $when = [DateTimeOffset]::FromUnixTimeSeconds($Record.time).LocalDateTime.ToString('g')
    $card.ToolTip = $when + [Environment]::NewLine + $active.Text + $dot + $load.Text + [Environment]::NewLine +
        'Four-minute minimum active count and peak systems, CPU and interval reply p99.' + [Environment]::NewLine +
        'Available memory stayed at or above ' + (Format-Amount $Record.available_mib) + ' MiB.'
    if ($Record.flight) {
        $response = if ($Record.response_p99_ms -gt 0) { (Format-FleetNumber $Record.response_p99_ms) + ' ms' } else { $dash }
        $queue = if ($Record.queue_p99_ms -gt 0) { (Format-FleetNumber $Record.queue_p99_ms) + ' ms' } else { $dash }
        $card.ToolTip += [Environment]::NewLine + 'Four-minute p99   Replies ' + $response + $dot + 'Station queue ' + $queue +
            [Environment]::NewLine + [Environment]::NewLine + $Record.flight.TimingDetails +
            [Environment]::NewLine + [Environment]::NewLine + $Record.flight.WorkDetails
    }
}
function Format-FleetNumber($Value) {
    if ($null -eq $Value) { return $dash }
    $Value.ToString('#,##0.##', [Globalization.CultureInfo]::InvariantCulture)
}
function Format-Loot($Recovered, $Listed, $Sold, $Minor) {
    ('NPC loot   ' + (Format-FleetNumber $Recovered) + ' recovered' + $dot + (Format-FleetNumber $Listed) + ' listed' + $dot + (Format-FleetNumber $Sold) + ' sold') +
        [Environment]::NewLine + 'Confirmed sales   ' + ([decimal]$Minor / 100).ToString('#,##0.00', [Globalization.CultureInfo]::InvariantCulture) + ' ISK before fees' +
        [Environment]::NewLine + 'Only traced items count. Use the Loot listed or Loot sold roster filter to inspect pilots.'
}
function Update-FleetPanel {
    $f = $state.Frame
    $available = $f.enabled -and $f.running -and $f.HasFleetReadings -and
        ($f.online -or $f.slots -or $f.capacity -or $f.available_mib -gt 0)
    $ui.FleetToggle.Visibility = if ($available) { 'Visible' } else { 'Collapsed' }
    $open = $available -and $state.Summary -eq 'Fleet'
    $ui.FleetPanel.Visibility = if ($open) { 'Visible' } else { 'Collapsed' }
    if (-not $available) {
        if ($state.Summary -eq 'Fleet') { $state.Summary = 'Wallet' }
        return
    }
    $ui.FleetAction.Text = if ($open) { 'Wallet' } else { 'Fleet' }
    $ui.LossBadge.Visibility = if (-not $open -and $f.ship_losses -gt 0) { 'Visible' } else { 'Collapsed' }
    $ui.LossBadgeText.Text = if ($f.ship_losses -gt 999) { '999+ lost' } elseif ($f.ship_losses) { "$($f.ship_losses) lost" } else { '' }
    $run = if (-not $state.Connected) { 'Last reading ' + [Crucysian.PlayerBots.Snapshot]::Clock($f.time) }
        elseif ($f.started -gt 0) { 'This run' + $dot + (Format-Elapsed ($f.time - $f.started)) }
        else { 'This run' }
    $jumps = Format-FleetNumber $f.jumps
    $dockings = Format-FleetNumber $f.dockings
    $lost = Format-FleetNumber $f.ship_losses
    $payment = Format-FleetNumber $f.bounty_isk
    $count = Format-FleetNumber $f.bounty_payments
    $payments = if ($null -eq $f.bounty_payments) { 'Payment count unavailable' }
        elseif ($f.bounty_payments -eq 1) { '1 wallet journal payment' }
        else { "$count wallet journal payments" }
    $action = if ($open) { 'Return to wallet and market totals' } else { 'View fleet activity' }
    $ui.FleetToggle.ToolTip = $action, $run, "Bounties paid   $payment ISK", $payments,
        "Jumps   $jumps", "Dockings   $dockings", "Ships lost   $lost" -join [Environment]::NewLine
    if ($null -ne $f.LootUnits) {
        $loot = Format-FleetNumber $f.LootUnits
        $ui.FleetToggle.ToolTip += [Environment]::NewLine + "Loot units recovered   $loot"
        if ($null -ne $f.NpcLoot) {
            $traced = Format-Loot $f.NpcLoot $f.LootListed $f.LootSold $f.LootGrossMinor
            $ui.FleetToggle.ToolTip += [Environment]::NewLine + $traced
        }
    }
    if (-not $open) { return }
    $ui.FleetRun.Text = $run
    $ui.FleetRun.Foreground = if ($state.Connected) { '#99AFC6' } else { '#FFC785' }
    $ui.BountyTotal.Text = $payment
    $ui.BountyPayments.Text = $payments
    $ui.BountySummary.ToolTip = "Bounties paid   $payment ISK" + [Environment]::NewLine +
        $payments + [Environment]::NewLine + 'A payment can cover several kills. Only confirmed journal entries count.'
    $ui.FleetJumps.Text = Format-Compact $f.jumps $jumps
    $ui.FleetDockings.Text = Format-Compact $f.dockings $dockings
    $ui.FleetLosses.Text = Format-Compact $f.ship_losses $lost
    $ui.LootCard.Visibility = if ($null -ne $f.LootUnits) { 'Visible' } else { 'Collapsed' }
    if ($null -ne $f.LootUnits) {
        $ui.FleetLoot.Text = Format-Compact $f.LootUnits $loot
        $ui.LootCard.ToolTip = "$loot units of loot confirmed in cargo this run. Salvage is separate."
        if ($null -ne $f.NpcLoot) { $ui.LootCard.ToolTip += [Environment]::NewLine + $traced }
    }
    $ui.JumpsCard.ToolTip = "Jumps   $jumps" + [Environment]::NewLine + 'System changes observed in space while the pilot was online.'
    $ui.DockingsCard.ToolTip = "Dockings   $dockings" + [Environment]::NewLine + 'Observed arrivals from space at a station.'
    $ui.LossesCard.ToolTip = "Ships lost   $lost" + [Environment]::NewLine + 'Observed transitions from a ship to a capsule in space this run.'
}
function Update-PerformanceTip {
    $ui.Performance.Focusable = $true
    $tip = $ui.Performance.Text
    if (-not $state.Connected) { $tip = $ui.Updated.Text + [Environment]::NewLine + $tip }
    # This reading belongs to the latest frame, independently of the time
    # the owner may be inspecting in the history chart.
    if ($state.Frame.RamDetail) { $tip += [Environment]::NewLine + $state.Frame.RamDetail }
    $tip += [Environment]::NewLine + $state.Frame.DiskDetail
    if ($state.Frame.travel -and $state.Frame.travel.Details) {
        $tip += [Environment]::NewLine + [Environment]::NewLine + 'Travel this run' +
            [Environment]::NewLine + $state.Frame.travel.Details
    }
    $ui.Performance.ToolTip = $tip
}
function Set-ChartTab($Button, [bool]$Selected) {
    if ($Selected) {
        $Button.Background = '#19443F'
        $Button.Foreground = '#9CFFEB'
        $Button.BorderBrush = '#3B826F'
        [Windows.Automation.AutomationProperties]::SetItemStatus($Button, 'Selected')
    } else {
        $Button.Background = $Button.BorderBrush = 'Transparent'
        $Button.Foreground = '#A7C0D6'
        [Windows.Automation.AutomationProperties]::SetItemStatus($Button, '')
    }
}
function Set-LoadView([string]$Name, [switch]$SelectOnly) {
    $state.LoadView = $Name
    foreach ($tab in 'Latency','Pilots','Cpu','Ram','Disk') {
        Set-ChartTab $ui['Load' + $tab] ($Name -eq $tab)
    }
    $ui.LoadSecondary.Foreground = if ($Name -in 'Cpu','Disk') { '#A7C0D6' } else { '#BEB1FF' }
    if (-not $SelectOnly -and $state.Summary -eq 'Capacity') { Update-CapacityPanel }
}
function Open-FactoryReport($Row) {
    if (-not $state.Factory -or -not $Row -or -not $ui.FactoryList.Items.Contains($Row)) { return }
    $pilot = $state.Frame.GetPilot($Row.Slot)
    if (-not $pilot.factory -or $pilot.id -ne $Row.Character -or $pilot.factory.job -ne $Row.Report.job) { return }
    # Only an explicit click or Enter can change the controlled pilot.
    Reset-Roster $pilot.slot
    if ($state.Selected -ne $pilot.slot) { return }
    $state.FactoryDetail = $true
    Update-FactoryPanel
    [void]$ui.FactoryBack.Focus()
}
function Close-FactoryPage {
    if ($state.FactoryDetail) {
        $state.FactoryDetail = $false
        Update-FactoryPanel
        if ($ui.FactoryList.SelectedItem) {
            $ui.FactoryList.ScrollIntoView($ui.FactoryList.SelectedItem)
            $ui.FactoryList.UpdateLayout()
            $item = $ui.FactoryList.ItemContainerGenerator.ContainerFromItem($ui.FactoryList.SelectedItem)
            if ($item) { [void]$item.Focus(); return }
        }
        [void]$ui.FactoryList.Focus()
    } elseif ($state.FactoryFromJobs) {
        Set-Jobs $true
        [void]$ui.FactoryOpen.Focus()
    } else { Set-Jobs $false }
}
function Update-FactoryPanel {
    $frame = $state.Frame
    $pilot = if ($state.FactoryDetail) { $frame.GetPilot($state.Selected) }
    if (-not $pilot.factory) { $state.FactoryDetail = $false }
    $ui.FactoryOverview.Visibility = if ($state.FactoryDetail) { 'Collapsed' } else { 'Visible' }
    $ui.FactorySheet.Visibility = if ($state.FactoryDetail) { 'Visible' } else { 'Collapsed' }
    $ui.FactoryBack.ToolTip = if ($state.FactoryDetail) { 'Back to factory reports (Esc)' }
        elseif ($state.FactoryFromJobs) { 'Back to jobs and balances (Esc)' } else { 'Back to map (Esc)' }
    [Windows.Automation.AutomationProperties]::SetName($ui.FactoryBack, $ui.FactoryBack.ToolTip)
    $ui.FactoryStamp.Text = if (-not $state.Connected) { 'Last reading ' + [Crucysian.PlayerBots.Snapshot]::Clock($frame.time) }
        elseif ($state.FactoryDetail) { if (-not $pilot.online) { 'Pilot offline' } else { 'Pilot report' } }
        else { 'This run' }
    $ui.FactoryStamp.Foreground = if ($state.Connected) { '#BBCDE4' } else { '#FFC785' }
    if ($state.FactoryDetail) {
        $row = [Crucysian.PlayerBots.FactoryRow]::new($pilot, $frame.time)
        $report = $row.Report
        $identity = "$($pilot.slot)/$($pilot.id)/$($report.job)"
        if ($identity -ne $ui.FactorySheet.Tag) { $ui.FactorySheet.ScrollToTop(); $ui.FactorySheet.Tag = $identity }
        $ui.FactoryPhase.Text = $report.Stage.ToUpperInvariant()
        $ui.FactoryPhase.Foreground = $report.Accent
        $ui.FactoryOperator.Text = $row.Operator
        $ui.FactoryOperator.ToolTip = $row.Operator
        $ui.FactoryProduct.Text = $row.Product
        $ui.FactoryPlace.Text = $report.Place
        $ui.FactoryJob.Text = $row.JobLabel
        $ui.FactoryJob.ToolTip = $row.JobLabel
        $ui.FactoryFeeLabel.Text = if ($report.phase -eq 'Quoted') { 'QUOTED FEE' } else { 'FACTORY FEE' }
        $ui.FactoryFee.Text = if ($report.Fee) { $report.Fee } else { $dash }
        $ui.FactoryFee.ToolTip = $ui.FactoryFee.Text
        $ui.FactoryTime.Text = $row.Schedule
        if ($report.phase -eq 'Quoted') { $ui.FactoryTime.Text = 'Quote only' }
        $ui.FactoryTime.ToolTip = $row.ToString()
        [Windows.Automation.AutomationProperties]::SetHelpText($ui.FactoryTime, $ui.FactoryTime.ToolTip)
        $ui.FactoryTrack.Visibility = if ($row.Timed) { 'Visible' } else { 'Collapsed' }
        $ui.FactoryTrack.ToolTip = $row.Timing
        $ui.FactoryElapsed.Visibility = $ui.FactoryTrack.Visibility
        $ui.FactoryElapsed.Text = $row.Elapsed
        $ui.FactoryProgress.ScaleX = $row.Share
        $ui.FactoryDetail.Text = $report.Description
        $ui.FactoryOutput.Visibility = if ($pilot.jobs_delivered -gt 0 -or $pilot.built_units -gt 0) { 'Visible' } else { 'Collapsed' }
        $results = @(
            if ($null -ne $pilot.jobs_delivered) { (Format-FleetNumber $pilot.jobs_delivered) + $(if ($pilot.jobs_delivered -eq 1) { ' job delivered' } else { ' jobs delivered' }) }
            if ($null -ne $pilot.built_units) { (Format-FleetNumber $pilot.built_units) + $(if ($pilot.built_units -eq 1) { ' unit built' } else { ' units built' }) }
        )
        $ui.FactoryCollected.Text = 'This run' + $dot + ($results -join $dot)
        return
    }
    $book = $state.FactoryBook
    $unchanged = $book -and $book.Refresh($frame)
    if (-not $unchanged) { $state.FactoryBook = $book = $frame.Factories() }
    $ui.FactorySheet.Tag = $null
    foreach ($metric in 'Running','Ready','Delivered','Built') {
        $amount = $book.$metric
        $label = $ui['Factory' + $metric]
        $label.Text = Format-Compact $amount (Format-FleetNumber $amount)
        $scope = switch ($metric) {
            'Running' { 'Jobs last reported queued or building' }
            'Ready' { 'Jobs last reported ready for collection' }
            'Delivered' { 'Jobs collected this run' }
            'Built' { 'Units collected from completed jobs this run' }
        }
        $label.ToolTip = $scope + '   ' + (Format-FleetNumber $amount)
        [Windows.Automation.AutomationProperties]::SetName($label, $label.ToolTip)
    }
    $ui.FactoryEmpty.Visibility = if ($book.Rows.Count) { 'Collapsed' } else { 'Visible' }
    $ui.FactoryMetrics.ToolTip = $ui.FactoryRunning.ToolTip, $ui.FactoryReady.ToolTip, $ui.FactoryDelivered.ToolTip,
        $ui.FactoryBuilt.ToolTip, 'Counts include the last report from pilots now offline.' -join [Environment]::NewLine
    if ($unchanged) { return }
    $before = $ui.FactoryList.SelectedItem
    $focused = $ui.FactoryList.IsKeyboardFocusWithin
    Set-ListItems $ui.FactoryList $book.Rows
    if ($before) {
        $ui.FactoryList.SelectedIndex = $book.FindPilot($before)
        if ($focused -and $ui.FactoryList.SelectedItem) {
            $ui.FactoryList.ScrollIntoView($ui.FactoryList.SelectedItem)
            $ui.FactoryList.UpdateLayout()
            $container = $ui.FactoryList.ItemContainerGenerator.ContainerFromItem($ui.FactoryList.SelectedItem)
            if ($container) { [void]$container.Focus() }
        }
    }
}
function Set-Jobs([bool]$Open, [switch]$Factory, [switch]$Inspect) {
    $focus = $ui.JobsOpen.IsKeyboardFocusWithin -or $ui.JobsPanel.IsKeyboardFocusWithin -or
        $ui.FactoryPanel.IsKeyboardFocusWithin -or $ui.FactoryQuick.IsKeyboardFocusWithin -or $ui.PilotFactory.IsKeyboardFocusWithin
    $reset = $state.Duty -ge 0
    $wasFactory = $state.Factory
    if (-not $wasFactory) { $state.FactoryFromJobs = $state.Jobs }
    $state.Factory = [bool]$Factory
    $state.FactoryDetail = [bool]$Inspect
    $state.Jobs = $Open
    $state.Balances = $state.Progress = $false
    $state.Duty = -1
    if ($Open) { $state.Simulation = $false }
    Update-SimulationPanel
    if ($reset) { Update-Roster -Reset }
    if ($focus) {
        if ($state.Factory) { [void]$ui.FactoryBack.Focus() }
        elseif ($state.Jobs) { [void]$ui.JobsClose.Focus() }
        elseif ($wasFactory) { [void]$ui.FactoryQuick.Focus() }
        else { [void]$ui.JobsOpen.Focus() }
    }
}
function Update-Jobs {
    $available = $state.Frame.enabled -and $state.Frame.running
    if (-not $available) { $state.Jobs = $state.Balances = $state.Progress = $false; $state.Duty = -1 }
    $ui.ProgressOpen.Visibility = if ($available -and ($state.Frame.HasProgress -or $state.Progress)) { 'Visible' } else { 'Collapsed' }
    $ui.JobsOpen.Visibility = if ($available) { 'Visible' } else { 'Collapsed' }
    $factory = $available -and $state.Frame.HasFactory
    $ui.FactoryOpen.Visibility = $ui.FactoryQuick.Visibility = if ($factory) { 'Visible' } else { 'Collapsed' }
    if (-not $state.Jobs -or -not $factory) { $state.Factory = $false }
    $ui.FactoryPanel.Visibility = if ($state.Factory) { 'Visible' } else { 'Collapsed' }
    $ui.JobsPanel.Visibility = if ($state.Jobs -and -not $state.Factory) { 'Visible' } else { 'Collapsed' }
    if ($state.Factory) { Update-FactoryPanel; return }
    $state.FactoryDetail = $false
    $state.FactoryBook = $null
    if ($null -ne $ui.FactoryList.ItemsSource) { $ui.FactoryList.ItemsSource = $null }
    if (-not $state.Jobs) { return }
    $ui.ProgressOpen.Content = if ($state.Progress) { 'Jobs' } else { 'Progress' }
    $ui.ProgressOpen.ToolTip = if ($state.Progress) { 'Show jobs and clear the progress filter' } else { 'Show industry, ship and corporation milestones' }
    if ($state.Progress) {
        $counts = $state.Frame.ProgressReport()
        $ui.JobsSwitch.Content = 'Balances'
        $ui.JobsSwitch.ToolTip = 'Show available ISK and clear the progress filter'
        $ui.JobsTitle.Text = 'PROGRESS'
        $ui.JobsTitle.ToolTip = 'Online pilots can reach several milestones. Training requires at least level I.' + [Environment]::NewLine +
            'Upgraded ships exclude capsules, shuttles and rookie ships. Batches count confirmed deliveries this run.'
        $ui.JobsShare.Text = 'Milestones' + $dot + (Format-Amount $counts.Total) + ' online'
        $ui.JobsFirst.Text = 'Orders'
        $ui.JobsFirst.ToolTip = 'Pilots with at least one open order at their last check'
        $ui.JobsSecond.Text = 'Traded'
        $ui.JobsSecond.ToolTip = 'Pilots with at least one confirmed fill this run'
        $founder = if ($null -eq $counts.Closest) { 'No trained founder with a known balance' }
            else { 'Founder #' + $counts.Founder + $dot + (Format-Amount $counts.Closest) + ' / ' + (Format-Amount $state.Frame.founder_reserve) + ' ISK' }
        $ui.JobsNote.ToolTip = $founder + [Environment]::NewLine +
            'Best wallet among trained pilots in NPC corporations with a ship. The target covers the ' +
            (Format-Amount $state.Frame.corporation_fee) + ' ISK fee and a working reserve.' + [Environment]::NewLine +
            'Represented by online pilots' + $dot + $counts.Corporations + ' player corporations' + $dot + $counts.Alliances + ' alliances'
    } elseif ($state.Balances) {
        $counts = $state.Frame.Wallets()
        $ui.JobsSwitch.Content = 'Jobs'
        $ui.JobsSwitch.ToolTip = 'Show jobs and clear the balance filter'
        $median = if ($null -eq $counts.Median) { $dash } else { $counts.Median.ToString('#,##0.##', [Globalization.CultureInfo]::InvariantCulture) }
        $ui.JobsTitle.Text = 'WALLETS' + $dot + (Format-Amount $counts.Total)
        $ui.JobsTitle.ToolTip = (Format-Amount $counts.Available) + ' ISK in known wallets across all online pilots.' + [Environment]::NewLine +
            'Balances exclude escrow and inventory. Unread wallets do not count toward the median.'
        $ui.JobsShare.Text = "Median  $median ISK"
        $ui.JobsShare.ToolTip = $ui.JobsShare.Text + [Environment]::NewLine + $ui.JobsTitle.ToolTip
        $ui.JobsFirst.Text = 'Orders'
        $ui.JobsFirst.ToolTip = 'Pilots with at least one open order at their last check'
        $ui.JobsSecond.Text = 'Traded'
        $ui.JobsSecond.ToolTip = 'Pilots with at least one confirmed fill this run'
        $ui.JobsNote.ToolTip = 'Counts are pilots. A pilot with open orders and a fill appears in both columns.' + [Environment]::NewLine + $ui.JobsTitle.ToolTip
    } else {
        $counts = $state.Frame.Assignments()
        $ui.JobsSwitch.Content = 'Balances'
        $ui.JobsSwitch.ToolTip = 'Show available ISK and clear the job filter'
        $ui.JobsTitle.Text = if ($counts.HasAssignments) { 'CURRENT JOBS' } else { 'CAREERS' }
        $ui.JobsTitle.ToolTip = 'All online pilots, across every system. Active and in space can overlap.'
        $ui.JobsShare.Text = 'Share' + $dot + (Format-Amount $counts.Total) + ' online'
        $ui.JobsFirst.Text = 'Active'
        $ui.JobsFirst.ToolTip = 'Recent work, excluding pilots on pause or recall'
        $ui.JobsSecond.Text = 'In space'
        $ui.JobsSecond.ToolTip = 'Online pilots away from a station'
        $ui.JobsNote.ToolTip = 'A pilot can take a different job for one trip. An arrow in the roster shows the change from career to assignment. The activity column shows the latest action.'
    }
    if (-not $state.Balances) { $ui.JobsShare.ToolTip = $ui.JobsTitle.ToolTip }
    for ($i = 0; $i -lt $counts.Rows.Length; $i++) {
        $row = $counts.Rows[$i]
        $button = $ui.JobsRows.Children[$i]
        $selected = $state.Duty -eq $i
        $button.Visibility = if ($state.Progress -or $i -lt 6 -or $selected -or $row.Total) { 'Visible' } else { 'Collapsed' }
        if (-not $selected -and $button.Visibility -eq 'Collapsed') { continue }
        $button.Content = $row
        $button.Background = if ($selected) { '#193D48' } else { '#101F32' }
        $button.BorderBrush = if ($selected) { '#6BE5D5' } else { '#20364B' }
        $action = if ($selected) { 'Clear this filter' } else { 'Filter the pilot list' }
        $label = $row.Label + $dot + (Format-Amount $row.Total) + ' online'
        if ($state.Balances -or $state.Progress) {
            $label += $dot + (Format-Amount $row.FirstCount) + ' with orders' + $dot + (Format-Amount $row.SecondCount) + ' traded'
        } else {
            $label += $dot + (Format-Amount $row.Working) + ' active' + $dot + (Format-Amount $row.Flying) + ' in space'
            if ($counts.HasAssignments) { $label += $dot + (Format-Amount $row.Covering) + ' on temporary duty' }
        }
        $button.ToolTip = $label + [Environment]::NewLine + $action
        [Windows.Automation.AutomationProperties]::SetName($button, $label + $dot + $action)
    }
    $ui.JobsNote.Text = if ($state.Duty -ge 0) { $counts.Rows[$state.Duty].Label + ' filter on' + $dot + 'Select again to clear' }
        elseif ($state.Progress) { $founder }
        elseif ($state.Balances) { (Format-Amount $counts.WithOrders) + ' with orders' + $dot + (Format-Amount $counts.Traded) + ' traded' + $dot + 'Select a range to filter' }
        elseif ($state.Frame.HighestMission -gt 0) { 'Paid' + $dot + (Format-Amount $state.Frame.SecurityPaid) + ' Security' + $dot + (Format-Amount $state.Frame.DistributionPaid) + ' Distribution' + $dot + (Format-Amount $state.Frame.MissionLP) + ' LP' }
        elseif ($counts.HasAssignments) { (Format-Amount $counts.Covering) + ' on temporary duty' + $dot + 'Select a job to filter' }
        else { 'Select a career to filter the pilots below' }
}
function Set-SimulationView([string]$Name) {
    $state.SimulationView = $Name
    foreach ($tab in 'Finish','Phases','Activity','Writes') { Set-ChartTab $ui['Sim' + $tab] ($Name -eq $tab) }
    if ($state.Simulation) { Update-SimulationPanel }
}
function Set-Simulation([bool]$Open) {
    if ($Open -and $state.Jobs) { Set-Jobs $false }
    $focus = $ui.SimulationToggle.IsKeyboardFocusWithin -or $ui.SimulationPanel.IsKeyboardFocusWithin
    $state.Simulation = $Open -and $state.Summary -eq 'Capacity'
    Update-SimulationPanel
    if ($focus) {
        if ($state.Simulation) { [void]$ui.SimScope.Focus() }
        else { [void]$ui.SimulationToggle.Focus() }
    }
}
function Update-SimulationPanel {
    $frame = $state.Frame
    $open = $state.Summary -eq 'Capacity'
    if (-not $open) { $state.Simulation = $false }
    $ui.SimulationToggle.Visibility = if ($open -and ($frame.ReportsTiming -or $state.Simulation)) { 'Visible' } else { 'Collapsed' }
    $ui.SimAction.Text = if ($state.Simulation) { 'Show map' } else { 'Simulation' }
    $ui.SimulationToggle.ToolTip = if ($state.Simulation) { 'Restore the star map (Esc)' }
        else { 'Show server tick timing, mining and combat for all players beside the capacity record.' }
    [Windows.Automation.AutomationProperties]::SetName($ui.SimulationToggle, $ui.SimAction.Text)
    $ui.SimulationPanel.Visibility = if ($state.Simulation) { 'Visible' } else { 'Collapsed' }
    Update-Jobs
    $ui.MapView.Visibility = if ($state.Simulation -or $state.Jobs) { 'Collapsed' } else { 'Visible' }
    if (-not $state.Simulation) { return }

    $report = $frame.simulation
    # The host samples real intervals, even in an accelerated development run.
    $live = $state.Connected -and $report.Available -and $report.Current([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())
    $ui.TickChart.ObserveSimulation($frame, $state.SimulationView, $live)
    $totals = if ($report.Available) { $report.totals }
    $ui.SimSystems.Text = if ($totals) { $totals.SystemShare } else { $dash }
    $ui.SimPilots.Text = if ($totals) { $totals.PilotShare } else { $dash }
    $ui.SimSystems.Tag = if ($totals) { $totals.SystemTiming }
    $ui.SimPilots.Tag = if ($totals) { $totals.PilotTiming }
    foreach ($name in 'Missed','Cycles','Ore','Hits','Kills') {
        $field = switch ($name) { 'Kills' { 'npc_kills' } default { $name } }
        $value = $totals.$field
        $ui['Sim' + $name].Text = if ($value -ge 0) { Format-Compact $value (Format-FleetNumber $value) } else { $dash }
    }
    $ui.SimMissed.Foreground = if ($totals.missed -gt 0) { '#FFB6A4' } else { '#B2DAFF' }
    $ui.SimStamp.Foreground = if ($live -and -not $report.lost_intervals) { '#B2C8DC' } else { '#FFC785' }
    $title = 'Server simulation for all players'
    if (-not $report.Available) {
        $ui.SimStamp.Text = 'Unavailable'
        $tip = 'No current server timing report. Missing intervals cannot count toward a capacity record.'
    } else {
        $duration = if ($totals.duration_ms -gt 0) { (Format-Elapsed ([Math]::Floor($totals.duration_ms / 1000))) + ' recorded' }
            else { 'Totals unavailable' }
        $clock = $report.latest.Clock
        $ui.SimStamp.Text = if ($live) { $duration } else { "Last reading $clock" }
        if ($report.lost_intervals -gt 0) { $ui.SimStamp.Text += $dot + (Format-FleetNumber $report.lost_intervals) + ' missing' }
        $tip = $duration + $dot + "Latest interval ended $clock" + [Environment]::NewLine +
            'Missing intervals   ' + (Format-FleetNumber $report.lost_intervals) + $dot + 'Totals cover observed intervals only.'
        if (-not $live) { $tip = 'Last reading' + [Environment]::NewLine + $tip }
        if ($totals) {
            if ($totals.ticks -gt 0 -and $totals.pilot_ticks -gt 0) {
                $title += '. Within 50 milliseconds, system ticks ' + $totals.SystemShare + ', pilot ticks ' + $totals.PilotShare
            }
            $tip += [Environment]::NewLine + [Environment]::NewLine + $totals.TimingDetails +
                [Environment]::NewLine + [Environment]::NewLine + $totals.WorkDetails
        }
        $tip += [Environment]::NewLine + [Environment]::NewLine +
            'The chart below shows individual intervals. Capacity uses a separate four-minute window.'
    }
    $ui.SimScope.ToolTip = $tip
    [Windows.Automation.AutomationProperties]::SetName($ui.SimScope, $title + $dot + $ui.SimStamp.Text)
}
function Update-RecentLatency {
    $frame = $state.Frame
    $recent = $frame.recent
    # The pilot list can change between the manager's five-second samples.
    if (-not $state.Connected -or $state.Summary -ne 'Capacity' -or -not $recent.HasSamples -or
        $frame.paused -or $frame.online -ne $frame.target -or $frame.active -le 0 -or $frame.target -le 0) {
        if ($ui.RecentLatency.Visibility -ne 'Collapsed') {
            $ui.RecentLatency.Visibility = 'Collapsed'
            $ui.RecentLatency.ToolTip = $null
            $ui.RecentServer.Text = $ui.RecentQueue.Text = $ui.RecentTime.Text = ''
            [Windows.Automation.AutomationProperties]::SetName($ui.RecentLatency, '')
        }
        return
    }
    $duration = Format-Elapsed $recent.seconds
    $server = $recent.ServerShare
    $queue = $recent.QueueShare
    $ui.RecentServer.Text = $server + ' server'
    $ui.RecentQueue.Text = $queue + ' queue'
    $ui.RecentTime.Text = 'Last ' + $duration
    $pilots = if ($frame.online -eq 1) { 'one pilot online' } else { 'all ' + (Format-Amount $frame.online) + ' pilots online' }
    $ui.RecentLatency.ToolTip = 'Last ' + $duration + ' with ' + $pilots +
        [Environment]::NewLine + [Environment]::NewLine + $recent.Details
    if ($frame.ReportsTiming) {
        $ui.RecentLatency.ToolTip += [Environment]::NewLine +
            'The four-minute p99 target is 50 ms for both replies and queue waits.' + [Environment]::NewLine +
            'The separate five-second check allows p99 up to 150 ms.'
    }
    if ($server -eq $dash) { $server = 'unavailable' }
    if ($queue -eq $dash) { $queue = 'unavailable' }
    $summary = "Within 150 milliseconds over the last $duration. Server round trips $server. Station queue $queue."
    if ($recent.travel -and $recent.travel.Details) { $summary += ' ' + $recent.travel.Details }
    [Windows.Automation.AutomationProperties]::SetName($ui.RecentLatency, $summary)
    $ui.RecentLatency.Visibility = 'Visible'
}
function Set-CapacityLayout {
    if ($state.Summary -ne 'Capacity') { return }
    $history = $null -ne $state.Frame.load_history
    $ui.CapacityHistory.Visibility = if ($history) { 'Visible' } else { 'Collapsed' }
    $ranges = $history -and $null -ne $state.Frame.periods -and $state.Frame.periods.Available
    $ui.LoadSpan.Visibility = if ($ranges) { 'Visible' } else { 'Collapsed' }
    if (-not $ranges) { $state.LoadPeriod = 0 }
    $ui.SpanName.Text = switch ($state.LoadPeriod) { 60 { '1h' } 720 { '12h' } default { '5m' } }
    $nextPeriod = switch ($state.LoadPeriod) { 60 { '12 hours' } 720 { '5 minutes' } default { '1 hour' } }
    $ui.LoadSpan.ToolTip = 'Show up to ' + $nextPeriod + ' from this run.' + [Environment]::NewLine +
        '5m uses live readings. 1h groups them by minute. 12h groups them every 12 minutes.' + [Environment]::NewLine +
        'Longer views show peak CPU, disk and five-second p99. Pilots and memory use the last reading in each group.'
    [Windows.Automation.AutomationProperties]::SetName($ui.LoadSpan, ('Chart range ' + $ui.SpanName.Text + '. Show ' + $nextPeriod))
    $disk = $state.Frame.HasDiskHistory
    $ram = $state.Frame.HasRamHistory
    $ui.LoadRam.Visibility = if ($ram) { 'Visible' } else { 'Collapsed' }
    if (-not $ram -and $state.LoadView -eq 'Ram') { Set-LoadView 'Latency' -SelectOnly }
    $ui.LoadDisk.Visibility = if ($disk) { 'Visible' } else { 'Collapsed' }
    if (-not $disk -and $state.LoadView -eq 'Disk') { Set-LoadView 'Latency' -SelectOnly }
    $narrow = ($disk -or $ram) -and $ui.CapacityPanel.ActualWidth -lt $(if ($ram) { 445 } else { 400 })
    $ui.LoadLatency.Content = if ($narrow) { 'p99' } else { 'Latency p99' }
    $padding = if ($ram -and $narrow) { '4,0' } else { '7,0' }
    foreach ($tab in 'Latency','Pilots','Cpu','Ram','Disk') { $ui['Load' + $tab].Padding = $padding }
    $recent = $ui.RecentLatency.Visibility -eq 'Visible'
    [Windows.Controls.Grid]::SetRowSpan($ui.CapacityCards, $(if ($history -or $recent) { 1 } else { 3 }))
    [Windows.Controls.Grid]::SetRowSpan($ui.RecentLatency, $(if ($history) { 1 } else { 2 }))
    # Preserve the progress bar, both records and the time axis even at the
    # minimum height. Details stay available on the cards and current mode.
    $height = $ui.CapacityPanel.ActualHeight
    $compact = $history -and $recent -and $height -lt 191
    $ui.CapacityPanel.RowDefinitions[0].Height = if ($compact) { '17' } else { '20' }
    $ui.SimulationToggle.Height = if ($compact) { 17 } else { 19 }
    $ui.GroupedCard.Padding = $ui.SpreadCard.Padding = if ($compact) { '9,0' } else { '9,2' }
    $ui.GroupedTotal.FontSize = $ui.SpreadTotal.FontSize = if ($compact) { 16 } else { 18 }
    $ui.CapacityHistory.Margin = if ($recent) { '0' } else { '0,4,0,0' }
    $ui.RecentLatency.Padding = if ($compact) { '0,1' } else { '0,3' }
    $ui.RecentLatency.FontSize = if ($ui.CapacityPanel.ActualWidth -lt 400) { 12 } else { 13 }
    $fullHeight = if ($recent) { 225 } else { 205 }
    $full = if ($history -and $height -lt $fullHeight) { 'Collapsed' } else { 'Visible' }
    $ui.GroupedLoad.Visibility = $ui.SpreadLoad.Visibility = $ui.CapacityRun.Visibility = $full
}
function Update-CapacityPanel {
    $reading = $state.Frame.capacity
    $available = $state.Frame.enabled -and $state.Frame.running -and $reading -and $reading.required -gt 0
    $ui.CapacityToggle.Visibility = if ($available) { 'Visible' } else { 'Collapsed' }
    $open = $available -and $state.Summary -eq 'Capacity'
    if (-not $available -and $state.Summary -eq 'Capacity') { $state.Summary = 'Wallet' }
    $ui.CapacityAction.Text = if ($open) { 'Wallet' } else { 'Capacity' }
    $ui.CapacityToggle.ToolTip = if ($open) { 'Return to wallet and market totals' }
        elseif ($state.Frame.ReportsTiming) { 'Compare pilot capacity and open server simulation timing' }
        else { 'Compare grouped and spread-out pilots' }
    $ui.CapacityPanel.Visibility = if ($open) { 'Visible' } else { 'Collapsed' }
    Update-RecentLatency
    Update-SimulationPanel
    if (-not $open) { return }
    $mode = if ($reading.grouped) { 'Grouped' } else { 'Spread out' }
    $source = if ($reading.automatic) { 'Auto' } else { 'Manual' }
    $ui.CapacityMode.Text = $mode + $dot + $source
    Show-CapacityRecord 'Grouped' $reading.grouped_record
    Show-CapacityRecord 'Spread' $reading.spread_record
    Set-CapacityLayout
    if ($null -ne $state.Frame.load_history) {
        if ($state.LoadPeriod) {
            $points = $state.Frame.periods.hour
            if ($state.LoadPeriod -eq 720) { $points = $state.Frame.periods.night }
            $ui.LoadChart.ObserveRange($points, $state.LoadView, $state.Connected, $state.Frame.VolumeLetter, $state.LoadPeriod)
        } else {
            $ui.LoadChart.Observe($state.Frame.LoadReadings(), $state.LoadView, $state.Connected, $state.Frame.VolumeLetter)
        }
    }
    $ui.CapacityNote.Text = if ($state.Connected) { $reading.waiting }
        else { 'Last reading ' + [Crucysian.PlayerBots.Snapshot]::Clock($state.Frame.time) }
    $ui.CapacityNote.Foreground = if ($state.Connected) { '#D4E4F1' } else { '#FFC785' }
    $ui.CapacityNote.ToolTip = if ($state.Connected) {
        $reading.waiting + [Environment]::NewLine +
            'Four continuous minutes with all pilots online, at least two thirds active,' + [Environment]::NewLine +
            'CPU at or below 70%, stable connections and enough game requests.' + [Environment]::NewLine +
            'Each five-second interval needs reply p99 at or below 150 ms.'
    } else { $ui.CapacityNote.Text + $dot + $reading.waiting }
    if ($state.Frame.ReportsTiming) {
        $ui.CapacityNote.ToolTip += [Environment]::NewLine +
            'Four-minute p99 for both replies and queue waits must be 50 ms or less.' + [Environment]::NewLine +
            'At least 99% of occupied system ticks and pilot ticks must finish within 50 ms.' + [Environment]::NewLine +
            'Each interval needs finish p99 at or below 100 ms and a maximum of 250 ms.' + [Environment]::NewLine +
            'No missed one-second deadlines or gaps in server timing.'
    }
    $ui.CapacityTime.Text = (Format-Elapsed $reading.seconds) + ' / ' + (Format-Elapsed $reading.required)
    $fraction = [Math]::Max(0.0, [Math]::Min(1.0, $reading.seconds / [double]$reading.required))
    $ui.CapacityProgress.RenderTransform = [Windows.Media.ScaleTransform]::new($fraction, 1.0)
    $run = if ($state.Connected) { 'This run' } else { 'At last check' }
    $ui.CapacityRun.Text = $run + $dot + (Format-Amount $reading.visited) + ' systems visited' + $dot + 'Peak CPU ' + $reading.peak_cpu + '%'
    $peak = if ($reading.worst_p99 -gt 0) { (Format-Amount $reading.worst_p99) + ' ms' } else { 'No samples' }
    $ui.CapacityRun.ToolTip = $ui.CapacityRun.Text + [Environment]::NewLine + 'Lowest free memory ' + (Format-Amount $reading.min_free) + ' MiB' +
        $dot + 'Highest round-trip p99 ' + $peak + $dot + (Format-Amount $state.Frame.errors) + ' connection errors'
    if ($null -ne $reading.station_wait_ms) {
        $queue = 'Latest station queue p99   '
        $queue += if ($reading.station_wait_ms -gt 0) {
            (Format-FleetNumber $reading.station_wait_ms) + ' ms of local waiting before sending a request.'
        } else { 'No samples.' }
        $ui.CapacityRun.ToolTip += [Environment]::NewLine + $queue
        $ui.CapacityNote.ToolTip += [Environment]::NewLine + $queue + [Environment]::NewLine + 'The queue p99 limit per five-second interval is 150 ms.'
    }
    $ui.CapacityMode.ToolTip = $ui.CapacityRun.ToolTip
    [Windows.Automation.AutomationProperties]::SetHelpText($ui.GroupedActive, $ui.GroupedCard.ToolTip)
    [Windows.Automation.AutomationProperties]::SetHelpText($ui.SpreadActive, $ui.SpreadCard.ToolTip)
}
function Update-SummaryPanels([string]$Toggle) {
    if ($Toggle) { $state.Summary = if ($state.Summary -eq $Toggle) { 'Wallet' } else { $Toggle } }
    Update-CapacityPanel
    Update-FleetPanel
    $ui.WalletPanel.Visibility = if ($state.Summary -eq 'Wallet') { 'Visible' } else { 'Hidden' }
}
function Show-Snapshot($Frame) {
    if (-not $state.Connected -or $Frame.time -ne $state.Frame.time -or $Frame.started -ne $state.Frame.started) {
        $state.ReadingAge.Restart()
    }
    $prior = if ($state.Connected) { $state.Frame }
    if ($prior) { $prior.StopSignal() }
    # A remote session can begin while the window is already on screen.
    $motion = $state.Visible -and (Test-PlayerMotion)
    if ($state.Motion -ne $motion) { Set-StarMotion $state.Visible }
    $Frame.ObserveTrades($prior, $motion)
    $ui.FillHint.Visibility = if ($Frame.NewFills) { 'Visible' } else { 'Collapsed' }
    if ($Frame.NewFills) { $ui.FillHint.Text = 'Pilot fills +' + (Format-Amount $Frame.NewFills) + $dot + 'May be remote' }
    if ($Frame.started -ne $state.Frame.started) {
        $state.Selected = 0
        $state.Simulation = $false
        $state.Jobs = $false
        $state.Balances = $state.Progress = $false
        $state.Duty = -1
        $state.Market = $false
        $state.System = 0L
        $ui.Atlas.Fit()
    } elseif ($state.Selected -and $state.Frame) {
        $former = $state.Frame.GetPilot($state.Selected)
        $replacement = $Frame.GetPilot($state.Selected)
        if ($former.id -gt 0 -and $former.id -ne $replacement.id) { $state.Selected = 0 }
    }
    $state.Frame = $Frame
    $state.Connected = $true
    Update-SummaryPanels
    if (-not $prior) { $ui.Uptime.ClearValue([Windows.Controls.TextBlock]::ForegroundProperty) }
    $ui.Updated.Text = 'Updated ' + [Crucysian.PlayerBots.Snapshot]::Clock($Frame.time)
    $limit = $Frame.daily_cents / 100.0
    $ui.AIStatus.Text = if (-not $Frame.ai) { 'Paid AI is off' }
        elseif (-not $Frame.running) { 'Paid AI configured' }
        elseif ($Frame.ai_paused) { 'AI paused until restart' }
        elseif ($Frame.ai_limited -and $Frame.ai_spent -lt $limit) { 'Too little left for the next call' }
        elseif ($Frame.ai_limited) { 'Daily AI limit reached' }
        elseif ($Frame.paused) { 'AI on group hold' }
        elseif ($Frame.ai_calls) { 'AI trips ' + (Format-Amount $Frame.ai_applied) + $dot + 'Calls ' + (Format-Amount $Frame.ai_calls) }
        else { 'Paid AI' }
    $ui.AIStatus.ToolTip = if ($Frame.ai -and -not $Frame.running) { 'No active run to report.' }
        elseif ($Frame.ai) {
        'This run' + [Environment]::NewLine + 'Calls attempted   ' + (Format-Amount $Frame.ai_calls) +
            [Environment]::NewLine + 'Valid choices   ' + (Format-Amount $Frame.ai_choices) +
            [Environment]::NewLine + 'Choices applied   ' + (Format-Amount $Frame.ai_applied)
    } else { 'Trip choices use the usual game rules.' }
    if ($Frame.ai -and $Frame.paused -and -not $Frame.ai_paused) {
        $ui.AIStatus.ToolTip += [Environment]::NewLine + 'Paid choices stay on hold even for individually resumed pilots.'
    }
    $ui.AICost.ToolTip = 'Estimated spend includes outstanding reservations. The daily limit resets at midnight UTC.'
    if ($Frame.ai -and $Frame.ai_limited) {
        $reason = 'The remaining budget cannot cover the maximum cost of another call.'
        $ui.AIStatus.ToolTip += [Environment]::NewLine + $reason
        $ui.AICost.ToolTip += [Environment]::NewLine + $reason
    }
    $ui.AICost.Text = if ($Frame.ai -and (-not $Frame.running -or $Frame.ai_budget_known -eq $false)) {
        'Spend unavailable'
    } elseif ($Frame.ai -or $Frame.ai_spent -gt 0) {
        $culture = [Globalization.CultureInfo]::InvariantCulture
        $spent = if ($Frame.ai_spent -gt 0 -and $Frame.ai_spent -lt 0.01) { '<$0.01' }
            else { '$' + $Frame.ai_spent.ToString('0.00', $culture) }
        $ui.AICost.ToolTip = '$' + $Frame.ai_spent.ToString('0.00#######', $culture) + [Environment]::NewLine + $ui.AICost.ToolTip
        $spent + ' of $' + $limit.ToString('0.00', $culture) + ' today'
    } else { 'No paid calls enabled' }
    if (-not $Frame.enabled) {
        Set-Connection 'Disabled' '#AABDD2'
        Set-EmptyView 'Player bots are off' 'In Setup, choose Settings and continue past Your universe to enable player bots.' $true
    } elseif ($null -ne $Frame.preparation -and -not $Frame.running) {
        $progress = [Math]::Min(100, [Math]::Max(0, [int]$Frame.preparation))
        Set-Connection 'Preparing' '#B9A4FF'
        Set-EmptyView ("Preparing pilots  {0}%" -f $progress) 'Setting up local accounts. Your universe will start automatically when the accounts are ready.' $false
        $ui.EmptyAction.Visibility = 'Collapsed'
        $ui.PreparationTrack.Visibility = 'Visible'
        $ui.PreparationFill.Width = 3.0 * $progress
        $ui.Uptime.Text = 'Preparing accounts'
    } elseif (-not $Frame.running) {
        Set-Connection 'Offline' '#FFCC8C'
        if ($Frame.message -like 'Open Setup*') {
            Set-EmptyView 'Approval required' $Frame.message $true
        } else {
            Set-EmptyView 'Pilot manager offline' 'Start your universe with Start.bat. This view updates when the manager reports in.' $false
        }
    } else {
        $hasReadings = $null -ne $Frame.capacity -or $Frame.available_mib -gt 0
        $needsOwner = -not $hasReadings -and $Frame.message -like '*Play.bat*'
        if ($needsOwner) { Set-Connection 'Waiting for owner' '#FFCB88' }
        elseif ($Frame.OfflineRecalls -and $Frame.RecallingCount -eq $Frame.OfflineRecalls) { Set-Connection 'Recall pending' '#FFCB88' }
        elseif ($Frame.RecallingCount) { Set-Connection 'Recalling' '#93C7FF' }
        elseif ($Frame.AllHeld) { Set-Connection 'Docked and paused' '#D9B4FF' }
        elseif ($Frame.paused -and $Frame.PausedCount -lt $Frame.pilots.Length) { Set-Connection 'Group hold' '#D9B4FF' }
        elseif ($Frame.paused) { Set-Connection 'Paused' '#D9B4FF' }
        elseif (-not $hasReadings -and -not $Frame.online) { Set-Connection 'Starting' '#B9A4FF' }
        else { Set-Connection 'Live' '#68EADB' }
        $ui.Unavailable.Visibility = 'Collapsed'
        $ui.Population.Visibility = 'Visible'
        $ui.Legend.Visibility = 'Visible'
        $ui.Online.Text = Format-Amount $Frame.online
        $ui.Target.Text = '/ ' + (Format-Amount $Frame.target)
        $ui.Flying.Text = Format-Amount $Frame.in_space
        $ui.Active.Text = Format-Amount $Frame.active
        $ui.Systems.Text = Format-Amount $Frame.systems
        $net = $Frame.earned - $Frame.spent
        $ui.Net.Text = Format-FleetNumber $net
        $ui.Net.Foreground = if ($net -lt 0) { '#FFA593' } else { '#72EFDC' }
        $ui.Net.ToolTip = $ui.Net.Text + ' ISK net change across observed balances. Includes transfers and escrow.'
        $ui.Uptime.Text = if ($Frame.started -gt 0) { 'Running ' + (Format-Elapsed ($Frame.time - $Frame.started)) } else { 'This run' }
        Set-WalletAmount $ui.Earned $Frame.earned 'Observed increases this run'
        Set-WalletAmount $ui.Spent $Frame.spent 'Observed decreases this run'
        Set-Amount $ui.Trades $Frame.trades 'confirmed market fills'
        $ui.Trades.ToolTip = (Format-TradeDetails $Frame) + [Environment]::NewLine + 'Open orders for online pilots   ' + (Format-Amount $Frame.open_orders)
        $ui.Active.ToolTip = 'Pilots working in the last three minutes'
        if ($null -ne $Frame.capsules) { $ui.Active.ToolTip += $dot + 'In a capsule   ' + (Format-Amount $Frame.capsules) }
        Set-Amount $ui.Ore $Frame.ore 'units of ore mined'
        $ui.Performance.Text = if ($hasReadings) {
            $latency = if ($Frame.calls -eq 0) { $dash } else { '{0:0.##} ms' -f $Frame.p99_ms }
            'CPU {0}%{1}{2} MiB available{1}p99 {3}' -f $Frame.cpu, $dot, (Format-Amount $Frame.available_mib), $latency
        } else { 'Waiting for host readings' }
        Update-PerformanceTip
        $ui.Atlas.Update($Frame)
        $ui.FitMap.Visibility = if ($ui.Atlas.OccupiedCount) { 'Visible' } else { 'Collapsed' }
        $ui.AtlasEmpty.Text = if ($needsOwner) { 'Sign in through Play.bat' + [Environment]::NewLine + 'to claim the first GM account.' }
            else { 'No locations reported' }
        $ui.AtlasEmpty.Visibility = if ($ui.Atlas.OccupiedCount) { 'Collapsed' } else { 'Visible' }
        $ui.Trace.Observe($Frame)
        $ui.TraceHint.Text = if ($ui.Trace.Count -gt 1) {
            $change = $ui.Trace.Change.ToString('+#,##0;-#,##0;0', [Globalization.CultureInfo]::InvariantCulture)
            $span = Format-Elapsed $ui.Trace.SpanSeconds
            if ($ui.Trace.HasGaps) {
                if ($ui.Trace.Count -eq 2) { "$change ISK net" + $dot + "2 readings $span apart" }
                else { "$change ISK net over $span" + $dot + 'Gaps in readings' }
            } else { "$change ISK over the last $span" }
        }
            else { 'Waiting for another reading' }
    }
    Update-Receipt
    Update-TargetReceipt
    Update-Roster
}
function Stop-PlayerFeed {
    Show-LastReading
    $ui.Follow.IsEnabled = $false
    $ui.FollowChip.Visibility = 'Collapsed'
    if ($state.Feed) { $state.Feed.Dispose(); $state.Feed = $null }
    $state.Busy = $false
    $state.Request = $null
    Update-Commands
}
function Start-PlayerFeed {
    if (-not $state.Visible) { return }
    Stop-PlayerFeed
    $program = Get-ManagerPath
    if (-not (Test-Path -LiteralPath $program -PathType Leaf)) {
        Set-MonitorFailure 'This folder has no pilot manager. Open Setup from a complete Crucysian installation.' -Missing
        return
    }
    Set-Connection 'Connecting' '#ACC9E6'
    Set-Notice 'Waiting for the pilot manager...'
    $receive = [Action[Crucysian.PlayerBots.Snapshot,string]]{
        param($next, $failure)
        if ($next) { Show-Snapshot $next }
        else { Stop-PlayerFeed; Set-MonitorFailure $failure }
    }
    try {
        $state.Feed = [Crucysian.PlayerBots.Monitor]::new($program, $project, $window.Dispatcher, $receive)
        $state.Feed.Start()
    } catch {
        Stop-PlayerFeed
        Set-MonitorFailure 'The pilot monitor could not start. Check the installation and try again.'
    }
}
function Update-WindowActivity {
    $visible = $window.IsLoaded -and $window.IsVisible -and $window.WindowState -ne 'Minimized'
    if ($state.Visible -eq $visible) { return }
    $state.Visible = $visible
    Set-StarMotion $visible
    if ($visible) { Start-PlayerFeed } else { Stop-PlayerFeed }
}
function Open-PlayerSettings {
    try { Start-Process -FilePath (Join-Path $project 'Setup.bat') -WorkingDirectory $project -WindowStyle Hidden -ErrorAction Stop }
    catch { Set-Notice 'Could not open Setup.bat. Check that the whole folder was extracted.' '#FFC785' }
}
function Initialize-PlayerView($View) {
    foreach ($name in 'FitWindow','Surface','TitleBar','Minimize','Maximize','Close','Signal','Connection','Updated','Setup','Refresh',
        'Glimmer','Shimmer','Hero','SkyHost','AtlasHost','MapView','TraceHost','AtlasEmpty','FitMap','Legend','Population','Online','Target',
        'JobsOpen','JobsPanel','JobsClose','JobsRows','JobsTitle','JobsNote','JobsSwitch','ProgressOpen','JobsFirst','JobsSecond','JobsShare',
        'FactoryOpen','FactoryQuick','FactoryPanel','FactoryOverview','FactoryBack','FactoryClose','FactoryStamp','FactoryList','FactoryEmpty',
        'FactoryMetrics','FactoryRunning','FactoryReady','FactoryDelivered','FactoryBuilt','FactorySheet','FactoryPhase','FactoryOperator','FactoryProduct',
        'FactoryPlace','FactoryFeeLabel','FactoryFee','FactoryJob','FactoryTime','FactoryTrack','FactoryProgress','FactoryDetail',
        'FactoryElapsed','FactoryOutput','FactoryCollected',
        'FactoryOption','RecoveryOption','ListedOption','SoldOption','PilotFactory','PilotPhase','SafetyReport','RecoveryReport','RecoveryClock','LootCard','FleetLoot',
        'SecurityOption','DistributionOption','MissionsOption','PilotMissions','PilotPaid',
        'PopulationStats','PopulationLabel','TargetToggle','TargetAction','TargetEditor','TargetOnline','TargetInput','TargetRange',
        'TargetPreview','TargetLess','TargetMore','TargetCancel','TargetApply',
        'SimulationToggle','SimulationPanel','SimAction','SimScope','SimStamp','SimTimings','SimSystemLabel','SimSystems','SimPilots','SimMissed',
        'SimWork','SimCycles','SimOre','SimHits','SimKills','SimFinish','SimPhases','SimActivity','SimWrites','SimPrimary','SimSecondary','SimHost',
        'Active','Flying','Systems','PauseAll','PauseLabel','PauseIcon','RecallAll','Unavailable','EmptyHeading','EmptyBody','EmptyAction',
        'PreparationTrack','PreparationFill',
        'Net','Uptime','TraceHint','Earned','Spent','Trades','Ore','AIStatus','AICost','StopAI','Roster','Search','SearchHint','Filter',
        'WalletPanel','FleetToggle','FleetAction','FleetPanel','LossBadge','LossBadgeText','FleetRun','BountySummary','BountyTotal','BountyPayments',
        'JumpsCard','DockingsCard','LossesCard','FleetJumps','FleetDockings','FleetLosses',
        'FilterSystem','SystemFilterName','NoRoster','NoRosterText','ClearFilters','RosterCount','EventHeader','Details','Events','NoEvents',
        'CapsuleFilter','CapsuleOption','CapsuleAction','CapsuleTotal','CapsuleSummary','CapsuleReport','CapsuleActivity',
        'PilotName','PilotIdentity','PilotState','PilotWallet','PilotEarned','PilotSpent','PilotMarket','Back','Pause','Recall','Notice','Performance',
        'CapacityToggle','CapacityAction','CapacityPanel','CapacityMode','CapacityNote','CapacityTime','CapacityProgress','CapacityRun',
        'CapacityCards','CapacityHistory','LoadHost','LoadPrimary','LoadSecondary','LoadLatency','LoadPilots','LoadCpu','LoadRam','LoadDisk',
        'LoadSpan','SpanName',
        'RecentLatency','RecentServer','RecentQueue','RecentTime',
        'GroupedCard','GroupedTotal','GroupedActive','GroupedLoad','SpreadCard','SpreadTotal','SpreadActive','SpreadLoad',
        'MarketToggle','MarketLabel','ActivityTitle','MarketSummary','MarketPages','FillsPage','PricesPage','OrdersPage','StockPage','Receipts','Prices',
        'DepthPage','Depth',
        'Follow','FollowAction','FollowText','FollowChip','PilotFill','FillHint') {
        $ui[$name] = $View.FindName($name)
    }
    $ui.Atlas = New-Object Crucysian.PlayerBots.Atlas
    $ui.Trace = New-Object Crucysian.PlayerBots.Trace
    $ui.RecoveryTimer = [Windows.Threading.DispatcherTimer]::new([Windows.Threading.DispatcherPriority]::Background)
    $ui.RecoveryTimer.Interval = [TimeSpan]::FromSeconds(1)
    $ui.RecoveryTimer.Add_Tick({ Update-RecoveryClock })
    $ui.LoadChart = New-Object Crucysian.PlayerBots.LoadChart
    [void]$ui.LoadHost.Children.Add($ui.LoadChart)
    $ui.TickChart = New-Object Crucysian.PlayerBots.LoadChart
    [void]$ui.SimHost.Children.Add($ui.TickChart)
    [void]$ui.SkyHost.Children.Add((New-Object Crucysian.PlayerBots.Sky))
    [void]$ui.AtlasHost.Children.Add($ui.Atlas)
    [void]$ui.TraceHost.Children.Add($ui.Trace)
    $ui.Hero.Add_SizeChanged({
        $bounds = [Windows.Rect]::new($ui.Hero.RenderSize)
        $ui.Hero.Clip = [Windows.Media.RectangleGeometry]::new($bounds, 14, 14)
    })
    $ui.Atlas.Add_Picked({ param($systemId) Set-SystemFilter $systemId })
    $ui.Atlas.Add_Panned({ Stop-MapFollow -KeepView })
    $ui.CapacityToggle.Add_Click({ Update-SummaryPanels 'Capacity' })
    $ui.CapacityPanel.Add_SizeChanged({ Set-CapacityLayout })
    $ui.SimulationToggle.Add_Click({ Set-Simulation (-not $state.Simulation) })
    $ui.SimulationPanel.Add_SizeChanged({
        $ui.SimSystemLabel.Text = if ($ui.SimulationPanel.ActualWidth -lt 430) { 'Ticks ' + [char]0x2264 + '50 ms' }
            else { 'System ticks ' + [char]0x2264 + '50 ms' }
    })
    $ui.SimFinish.Add_Click({ Set-SimulationView 'Finish' })
    $ui.SimPhases.Add_Click({ Set-SimulationView 'Phases' })
    $ui.SimActivity.Add_Click({ Set-SimulationView 'Activity' })
    $ui.SimWrites.Add_Click({ Set-SimulationView 'Writes' })
    $ui.TickChart.Add_Changed({
        $ui.SimPrimary.Text = $ui.TickChart.Primary
        $ui.SimSecondary.Text = $ui.TickChart.Secondary
    })
    Set-SimulationView 'Finish'
    $ui.LoadChart.Add_Changed({
        $ui.LoadPrimary.Text = $ui.LoadChart.Primary
        $ui.LoadSecondary.Text = $ui.LoadChart.Secondary
    })
    $ui.LoadLatency.Add_Click({ Set-LoadView 'Latency' })
    $ui.LoadPilots.Add_Click({ Set-LoadView 'Pilots' })
    $ui.LoadCpu.Add_Click({ Set-LoadView 'Cpu' })
    $ui.LoadRam.Add_Click({ Set-LoadView 'Ram' })
    $ui.LoadDisk.Add_Click({ Set-LoadView 'Disk' })
    $ui.LoadSpan.Add_Click({
        $state.LoadPeriod = switch ($state.LoadPeriod) { 60 { 720 } 720 { 0 } default { 60 } }
        Update-CapacityPanel
    })
    Set-LoadView 'Latency'
    $ui.FleetToggle.Add_Click({ Update-SummaryPanels 'Fleet' })
    $ui.FitMap.Add_Click({ Stop-MapFollow })
    $ui.JobsOpen.Add_Click({ Set-Jobs $true })
    $ui.JobsClose.Add_Click({ Set-Jobs $false })
    $ui.FactoryQuick.Add_Click({ Set-Jobs $true -Factory })
    $ui.FactoryOpen.Add_Click({ Set-Jobs $true -Factory })
    $ui.FactoryClose.Add_Click({ Set-Jobs $false })
    $ui.FactoryBack.Add_Click({ Close-FactoryPage })
    $ui.PilotFactory.Add_Click({ Set-Jobs $true -Factory -Inspect })
    $ui.FactoryList.Add_PreviewKeyDown({
        if (($_.Key -eq 'Enter' -or $_.Key -eq 'Space') -and $ui.FactoryList.SelectedItem) {
            Open-FactoryReport $ui.FactoryList.SelectedItem
            $_.Handled = $true
        }
    })
    $ui.FactoryList.Add_PreviewMouseLeftButtonUp({
        $row = [Windows.Controls.ItemsControl]::ContainerFromElement($ui.FactoryList, $_.OriginalSource)
        if ($row -is [Windows.Controls.ListBoxItem] -and $row.IsSelected) {
            Open-FactoryReport $row.Content
            $_.Handled = $true
        }
    })
    $ui.ProgressOpen.Add_Click({
        $reset = $state.Duty -ge 0
        $state.Duty = -1
        $state.Balances = $false
        $state.Progress = -not $state.Progress
        Update-Jobs
        if ($reset) { Update-Roster -Reset }
    })
    $ui.JobsSwitch.Add_Click({
        $reset = $state.Duty -ge 0
        $state.Duty = -1
        $state.Progress = $false
        $state.Balances = -not $state.Balances
        Update-Jobs
        if ($reset) { Update-Roster -Reset }
    })
    foreach ($button in $ui.JobsRows.Children) {
        $button.Tag = $ui.JobsRows.Children.IndexOf($button)
        $button.Add_Click({
            $state.Duty = if ($state.Duty -eq $this.Tag) { -1 } else { [int]$this.Tag }
            Update-Jobs
            Update-Roster -Reset
        })
    }
    $ui.Follow.Add_Click({ Switch-MapFollow })
    $ui.FollowChip.Add_Click({ Stop-MapFollow })
    $ui.FilterSystem.Add_Click({ Set-SystemFilter 0 })
    $ui.Search.Add_TextChanged({ Update-Roster -Reset })
    $ui.Filter.Add_SelectionChanged({ Update-Roster -Reset })
    $ui.ClearFilters.Add_Click({ Reset-Roster })
    $ui.CapsuleFilter.Add_Click({ Reset-Roster -Capsules:($ui.Filter.SelectedItem -ne $ui.CapsuleOption) })
    foreach ($list in $ui.Receipts, $ui.Prices) {
        $list.Add_SizeChanged({
            param($sender)
            $height = $sender.ActualHeight - 4.0
            $slots = [Math]::Max(1.0, [Math]::Round($height / 47.0))
            $sender.Tag = [Math]::Max(38.0, [Math]::Floor($height / $slots) - 2.0)
        })
    }
    $ui.Roster.Add_SizeChanged({
        $height = $ui.Roster.ActualHeight - 4.0
        $slots = [Math]::Max(1.0, [Math]::Round($height / 49.0))
        $ui.Roster.Tag = [Math]::Max(39.0, [Math]::Floor($height / $slots) - 2.0)
    })
    $ui.Roster.Add_SelectionChanged({
        if ($state.Binding) { return }
        $state.Selected = [int]$ui.Roster.SelectedItem.slot
        Set-PilotDetails -Reset
    })
    $ui.MarketToggle.Add_Click({
        $state.Market = -not $state.Market
        Set-MarketPage 'Fills'
    })
    $ui.FillsPage.Add_Click({ Set-MarketPage 'Fills' })
    $ui.PricesPage.Add_Click({ Set-MarketPage 'Prices' })
    $ui.OrdersPage.Add_Click({ Set-MarketPage 'Orders' })
    $ui.StockPage.Add_Click({ Set-MarketPage 'Stock' })
    $ui.DepthPage.Add_Click({ Set-MarketPage 'Depth' })
    $ui.Depth.Add_PreviewMouseLeftButtonDown({
        $row = [Windows.Controls.ItemsControl]::ContainerFromElement($ui.Depth, $_.OriginalSource)
        if ($row -and $row.IsSelected) {
            $ui.Depth.UnselectAll()
            $_.Handled = $true
        }
    })
    $ui.Depth.Add_SelectionChanged({
        if (-not $state.Binding -and $ui.Depth.SelectedItem) { $ui.Depth.ScrollIntoView($ui.Depth.SelectedItem) }
    })
    $ui.Prices.Add_PreviewMouseLeftButtonDown({
        $row = [Windows.Controls.ItemsControl]::ContainerFromElement($ui.Prices, $_.OriginalSource)
        if ($row -is [Windows.Controls.ListBoxItem] -and $row.IsSelected) {
            $ui.Prices.UnselectAll()
            $_.Handled = $true
        }
    })
    $ui.Prices.Add_SelectionChanged({
        if (-not $state.Binding -and $ui.Prices.SelectedItem) { $ui.Prices.ScrollIntoView($ui.Prices.SelectedItem) }
    })
    $ui.Receipts.Add_SelectionChanged({
        if ($state.Binding -or $state.Selected -or -not $state.Frame) { return }
        $slot = [int]$ui.Receipts.SelectedItem.slot
        if ($slot -gt 0 -and $state.Frame.GetPilot($slot)) {
            Reset-Roster $slot
            # An unchanged market page survives a delta. The same receipt
            # must still be selectable after returning from pilot details.
            $ui.Receipts.UnselectAll()
        }
    })
    $ui.Events.Add_SelectionChanged({
        if ($state.Binding -or $state.Selected -or -not $state.Frame) { return }
        $slot = [int]$ui.Events.SelectedItem.slot
        if ($slot -gt 0 -and $state.Frame.GetPilot($slot)) { Reset-Roster $slot }
    })
    $ui.Back.Add_Click({ $ui.Roster.UnselectAll() })
    $ui.TargetToggle.Add_Click({ Open-TargetEditor })
    $ui.TargetInput.Add_TextChanged({ Update-TargetPreview })
    $View.Add_PreviewKeyDown({
        if ($state.TargetEdit -and $_.Key -eq 'Escape') { Close-TargetEditor; $_.Handled = $true }
    })
    $ui.TargetInput.Add_PreviewKeyDown({
        if ($_.Key -eq 'Up') { Step-Target 1; $_.Handled = $true }
        elseif ($_.Key -eq 'Down') { Step-Target -1; $_.Handled = $true }
    })
    $ui.TargetLess.Add_Click({ Step-Target (-$state.TargetEdit.Step) })
    $ui.TargetMore.Add_Click({ Step-Target $state.TargetEdit.Step })
    $ui.TargetCancel.Add_Click({ Close-TargetEditor })
    $ui.TargetApply.Add_Click({ Submit-Target })
    $ui.PauseAll.Add_Click({ Send-Control $state.GroupAction })
    $ui.Pause.Add_Click({ if ($state.Selected) { Send-Control $state.PersonAction $state.Selected } })
    $ui.RecallAll.Add_Click({ Send-Control 'recall' })
    $ui.Recall.Add_Click({ if ($state.Selected) { Send-Control 'recall' $state.Selected } })
    $ui.StopAI.Add_Click({ Send-Control 'stop-ai' })
    $ui.Setup.Add_Click({ Open-PlayerSettings })
    $ui.Refresh.Add_Click({ Start-PlayerFeed })
    $ui.EmptyAction.Add_Click({ if ($state.OfferSetup) { Open-PlayerSettings } else { Start-PlayerFeed } })
}

function Switch-WindowSize {
    $window.WindowState = if ($window.WindowState -eq 'Maximized') { 'Normal' } else { 'Maximized' }
}
function Connect-PlayerWindow {
    $area = [Windows.SystemParameters]::WorkArea
    $window.Width = [Math]::Min(1420.0, $area.Width - 44.0)
    $window.Height = [Math]::Min(842.0, $area.Height - 42.0)
    $window.MinWidth = [Math]::Min(900.0, $window.Width)
    $window.MinHeight = [Math]::Min(548.0, $window.Height)
    Set-PlayerLayout $window.Width $window.Height
    $window.Add_SizeChanged({ Set-PlayerLayout $window.ActualWidth $window.ActualHeight })
    $ui.TitleBar.Add_MouseLeftButtonDown({
        if ($_.ClickCount -eq 2) { Switch-WindowSize }
        elseif ($_.ButtonState -eq 'Pressed') { try { $window.DragMove() } catch { } }
    })
    $ui.Minimize.Add_Click({ $window.WindowState = 'Minimized' })
    $ui.Maximize.Add_Click({ Switch-WindowSize })
    $ui.Close.Add_Click({ $window.Close() })
    $window.Add_KeyDown({
        if (Invoke-MapShortcut $_.Key ([Windows.Input.Keyboard]::Modifiers)) { $_.Handled = $true }
        elseif ($_.Key -eq 'F5') { Start-PlayerFeed; $_.Handled = $true }
        elseif ($_.Key -eq 'F' -and [Windows.Input.Keyboard]::Modifiers -eq 'Control') {
            [void]$ui.Search.Focus(); $ui.Search.SelectAll(); $_.Handled = $true
        } elseif ($_.Key -eq 'Escape') {
            if ($state.Selected) { $ui.Roster.UnselectAll() }
            elseif ($state.Market -and $state.MarketPage -eq 'Prices' -and $ui.Prices.SelectedItem) { $ui.Prices.UnselectAll() }
            elseif ($state.Market -and $state.MarketPage -eq 'Depth' -and $ui.Depth.SelectedItem) { $ui.Depth.UnselectAll() }
            elseif ($state.Market) { $state.Market = $false; Set-PilotDetails -Reset }
            elseif ($state.Summary -ne 'Wallet') { Update-SummaryPanels 'Wallet' }
            else { Reset-Roster }
            $_.Handled = $true
        }
    })
    $window.Add_ContentRendered({ Update-WindowActivity })
    $window.Add_IsVisibleChanged({ Update-WindowActivity })
    $window.Add_StateChanged({ Update-WindowActivity })
    $window.Add_Closed({ $state.Visible = $false; Set-StarMotion $false; Stop-PlayerFeed })
}

if ($MyInvocation.InvocationName -ne '.') {
    try {
        Import-PlayerView
        [Crucysian.PlayerBots.Monitor]::UsePerMonitorDpi()
        $markup = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'PlayerBots.xaml'), [Text.Encoding]::UTF8)
        $window = [Windows.Markup.XamlReader]::Parse($markup)
        Initialize-PlayerView $window
        Connect-PlayerWindow
        try { [void]$window.ShowDialog() } finally { Stop-PlayerFeed }
    } catch {
        Add-Type -AssemblyName PresentationFramework
        [void][Windows.MessageBox]::Show('PlayerBots could not open. Check that the entire Crucysian folder was extracted.', 'Crucysian PlayerBots')
        exit 1
    }
}
