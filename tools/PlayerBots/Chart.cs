// Native PlayerBots window. Windows PowerShell 5.1 compiles this C# 5 helper
// in memory. The manager is the only source of the map, history and balances.
using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Animation;
using System.Windows.Threading;

namespace Crucysian.PlayerBots
{
    public sealed class Entry
    {
        public long time { get; set; }
        public string text { get; set; }
        public int slot { get; set; }
        public string Clock { get { return Snapshot.Clock(time); } }
        // WPF list-item automation peers use the data item's string for
        // screen readers, including when its row is still virtualized.
        public override string ToString() { return Clock + ", " + text; }
    }

    public sealed class MarketBoard
    {
        public Receipt[] offers { get; set; }
        public Receipt[] stock { get; set; }
        public MarketDepth[] depth { get; set; }
    }

    public sealed class DepthSide
    {
        public long units { get; set; }
        public int orders { get; set; }
        public int pilots { get; set; }
        public double best { get; set; }
        public string station { get; set; }
        public long @checked { get; set; }
        public string Volume { get { return Snapshot.Money(units); } }
        public GridLength Width { get { return new GridLength(Math.Max(0, units), GridUnitType.Star); } }
        public string Quote(bool bid)
        {
            if (units < 1) return bid ? "No bids observed" : "No asks observed";
            return (bid ? "Highest bid" : "Lowest ask") + "  " +
                best.ToString("N2", CultureInfo.InvariantCulture) + " ISK  \u00b7  " + Snapshot.Clock(@checked) +
                Environment.NewLine + station;
        }
    }

    public sealed class MarketDepth
    {
        public long ty { get; set; }
        public string item { get; set; }
        public DepthSide bids { get; set; }
        public DepthSide asks { get; set; }
        public string Participants
        {
            get {
                return Snapshot.Money(bids.pilots) + (bids.pilots == 1 ? " buyer" : " buyers") +
                    "  \u00b7  " + Snapshot.Money(asks.pilots) + (asks.pilots == 1 ? " seller" : " sellers");
            }
        }
        public string Wanted { get { return bids.Volume + " wanted"; } }
        public string Offered { get { return asks.Volume + " offered"; } }
        public string Bid { get { return bids.Quote(true); } }
        public string Ask { get { return asks.Quote(false); } }
        public string Count
        {
            get {
                return Snapshot.Money(bids.orders) + (bids.orders == 1 ? " buy order" : " buy orders") +
                    "  \u00b7  " + Snapshot.Money(asks.orders) + (asks.orders == 1 ? " sell order" : " sell orders");
            }
        }
        public override string ToString()
        {
            return item + "  \u00b7  " + Participants + Environment.NewLine + Wanted + "  \u00b7  " + Offered +
                Environment.NewLine + Count + Environment.NewLine + Bid + Environment.NewLine + Ask;
        }
        public string Detail { get { return ToString(); } }
    }

    public sealed class Receipt
    {
        public long time { get; set; }
        public int slot { get; set; }
        public bool buy { get; set; }
        public string system { get; set; }
        public string item { get; set; }
        public string counterparty { get; set; }
        public long quantity { get; set; }
        public double price { get; set; }
        public double? delta { get; set; }
        public string location { get; set; }
        public string PilotName { get; internal set; }
        public bool Stored { get; internal set; }
        public bool Standing { get; internal set; }
        public string Side { get { return Stored ? "HELD" : (buy ? "BUY" : "SELL"); } }
        public string Product { get { return Snapshot.Money(quantity) + " \u00d7 " + item; } }
        public string Place { get { return PilotName + "  \u00b7  " + system; } }
        public string UnitPrice { get { return Stored ? "In hangar" : price.ToString("N2", CultureInfo.InvariantCulture) + " ISK"; } }
        public string Movement
        {
            get
            {
                if (Stored || Standing) return Snapshot.Clock(time);
                if (!delta.HasValue) return "First fill";
                return delta.Value.ToString("+0.##;-0.##;0", CultureInfo.InvariantCulture) + "%";
            }
        }
        public string Detail
        {
            get
            {
                if (Stored || Standing)
                    return PilotName + "  \u00b7  " + Snapshot.Clock(time) + Environment.NewLine +
                        location + Environment.NewLine + Product + (Stored ? "" : " at " + UnitPrice + " each") +
                        Environment.NewLine + (Stored ? "Observed in this hangar. A player can place a buy order here." :
                        (buy ? "Open buy order at last check" : "Open sell order at last check"));
                return Snapshot.Clock(time) + "  \u00b7  " + counterparty + Environment.NewLine +
                    Place + Environment.NewLine + Product + " at " + UnitPrice + " each" + Environment.NewLine +
                    "Total  " + (price * quantity).ToString("N2", CultureInfo.InvariantCulture) + " ISK before fees" +
                    (delta.HasValue ? Environment.NewLine + Movement + " since the previous " +
                    (buy ? "buy" : "sale") + " here in the recent list" : "");
            }
        }
        public string Direction { get { return delta > 0 ? "#78EAD6" : (delta < 0 ? "#FFAC9E" : "#ABC4D7"); } }
        public override string ToString()
        {
            string place = PilotName + ", " + system + ", ";
            if (Stored) return place + Product + " in hangar, " + Movement;
            string action = Standing ? (buy ? "Buy order" : "Sell order") : (buy ? "Bought" : "Sold");
            return place + action + ", " + Product + " at " + UnitPrice + " each, " + Movement;
        }
    }

    // One side of one item at one station. Samples are in transaction
    // order. The time on the wire belongs only to the most recent fill.
    public sealed class PriceSeries
    {
        public string station { get; set; }
        public string system { get; set; }
        public string item { get; set; }
        public bool buy { get; set; }
        public long time { get; set; }
        public long quantity { get; set; }
        public double[] prices { get; set; }

        double low, high, change;
        DrawingImage chart;
        double Last { get { return prices[prices.Length - 1]; } }
        public string Side { get { return buy ? "BUY" : "SELL"; } }
        public string Place
        {
            get
            {
                return string.IsNullOrWhiteSpace(system) || station.StartsWith(system, StringComparison.OrdinalIgnoreCase)
                    ? station : system + " \u00b7 " + station;
            }
        }
        static string Isk(double value) { return value.ToString("#,##0.00####", CultureInfo.InvariantCulture) + " ISK"; }
        public string First { get { return "First " + Isk(prices[0]); } }
        public string UnitPrice { get { return Isk(Last); } }
        public string Movement
        {
            get
            {
                if (change == 0) return "0%";
                if (Math.Abs(change) < 0.01) return change > 0 ? "Up <0.01%" : "Down <0.01%";
                return change.ToString("+#,##0.##;-#,##0.##;0", CultureInfo.InvariantCulture) + "%";
            }
        }
        public string Summary
        {
            get { return prices.Length + " fills  \u00b7  " + quantity.ToString("N0", CultureInfo.InvariantCulture) +
                         " units  \u00b7  Last fill " + Snapshot.Clock(time); }
        }
        public string Range { get { return "Low " + Isk(low) + "  \u00b7  High " + Isk(high); } }
        public string Detail
        {
            get
            {
                return item + (buy ? " purchases" : " sales") + Environment.NewLine + Place +
                    Environment.NewLine + Summary + Environment.NewLine + First +
                    "  \u00b7  Latest " + UnitPrice + "  (" + Movement + ")" + Environment.NewLine + Range;
            }
        }
        public override string ToString() { return Detail; }
        public bool SameMarket(PriceSeries other)
        {
            return other != null && buy == other.buy && station == other.station &&
                   system == other.system && item == other.item;
        }
        bool SameFills(PriceSeries other)
        {
            if (!SameMarket(other) || quantity != other.quantity || time != other.time || prices.Length != other.prices.Length)
                return false;
            for (int i = 0; i < prices.Length; ++i) if (prices[i] != other.prices[i]) return false;
            return true;
        }
        bool Prepare()
        {
            if (string.IsNullOrWhiteSpace(station) || string.IsNullOrWhiteSpace(item) || prices == null ||
                prices.Length < 2 || prices.Length > 24 || quantity < prices.Length) return false;
            low = high = prices[0];
            foreach (double value in prices) {
                if (!(value > 0) || double.IsInfinity(value)) return false;
                low = Math.Min(low, value);
                high = Math.Max(high, value);
            }
            change = (Last - prices[0]) / prices[0] * 100;
            return !double.IsInfinity(change);
        }
        // Even deltas carry every price series. Keep unchanged lists bound
        // and isolate any incomplete row from the rest of the owner's desk.
        internal static PriceSeries[] Read(PriceSeries[] rows, PriceSeries[] previous)
        {
            if (rows == null) return null;
            int count = 0;
            bool unchanged = previous != null;
            foreach (PriceSeries row in rows) {
                if (row == null || !row.Prepare()) continue;
                int old = -1;
                if (previous != null) {
                    if (count < previous.Length && row.SameFills(previous[count])) old = count;
                    else old = Array.FindIndex(previous, row.SameFills);
                }
                if (old != count) unchanged = false;
                rows[count] = old < 0 ? row : previous[old];
                if (++count == 32) break;
            }
            if (unchanged && previous.Length == count) return previous;
            if (count != rows.Length) Array.Resize(ref rows, count);
            return rows;
        }

        static readonly SolidColorBrush Rise = Paint.Ink(255, 102, 232, 208);
        static readonly SolidColorBrush Fall = Paint.Ink(255, 255, 153, 143);
        static readonly SolidColorBrush Level = Paint.Ink(255, 159, 187, 219);
        [ScriptIgnore] public SolidColorBrush Direction { get { return change > 0 ? Rise : change < 0 ? Fall : Level; } }
        [ScriptIgnore] public DrawingImage Sparkline
        {
            get
            {
                if (chart != null) return chart;
                // Draw only when a visible template asks. No interpolation
                // beyond straight segments between observed unit prices.
                var line = new StreamGeometry();
                var area = new StreamGeometry();
                Point first = new Point(), last = first;
                using (var edge = line.Open())
                using (var fill = area.Open()) {
                    for (int i = 0; i < prices.Length; ++i) {
                        double x = 4 + 102.0 * i / (prices.Length - 1);
                        double y = high == low ? 17 : 28 - (prices[i] - low) / (high - low) * 22;
                        last = new Point(x, y);
                        if (i == 0) {
                            first = last;
                            edge.BeginFigure(first, false, false);
                            fill.BeginFigure(new Point(x, 34), true, true);
                        } else edge.LineTo(last, true, false);
                        fill.LineTo(last, true, false);
                    }
                    fill.LineTo(new Point(last.X, 34), true, false);
                }
                var drawing = new DrawingGroup();
                var ink = Direction;
                var c = ink.Color;
                using (DrawingContext dc = drawing.Open()) {
                    dc.DrawRectangle(Brushes.Transparent, null, new Rect(0, 0, 112, 34));
                    if (high != low) {
                        var guide = new Pen(Paint.Muted, .8) { DashStyle = DashStyles.Dot };
                        dc.DrawLine(guide, first, new Point(last.X, first.Y));
                        var shade = new LinearGradientBrush(Color.FromArgb(68, c.R, c.G, c.B),
                            Color.FromArgb(0, c.R, c.G, c.B), 90);
                        dc.DrawGeometry(shade, null, area);
                    }
                    dc.DrawGeometry(null, new Pen(ink, 1.8) { LineJoin = PenLineJoin.Round }, line);
                    dc.DrawEllipse(ink, null, first, 1.7, 1.7);
                    dc.DrawEllipse(Paint.Light(145, c.R, c.G, c.B), null, last, 6, 6);
                    dc.DrawEllipse(ink, null, last, 2.9, 2.9);
                    dc.DrawEllipse(Paint.Ice, null, last, 1.35, 1.35);
                }
                chart = new DrawingImage(drawing);
                chart.Freeze();
                return chart;
            }
        }
    }

    // A new fill usually moves one station to the top. Keep the other
    // row templates and their frozen charts in place on the UI thread.
    public sealed class PriceRows : ObservableCollection<PriceSeries>
    {
        PriceSeries[] source;
        public PriceRows(PriceSeries[] rows) : base(rows) { source = rows; }
        public void Apply(PriceSeries[] rows)
        {
            if (source == rows) return;
            for (int i = 0; i < rows.Length; ++i) {
                if (i == Count) { Add(rows[i]); continue; }
                if (this[i] == rows[i]) continue;
                int old = IndexOf(rows[i]);
                if (old > i) Move(old, i);
                else if (Array.IndexOf(rows, this[i], i + 1) >= 0) Insert(i, rows[i]);
                else this[i] = rows[i];
            }
            while (Count > rows.Length) RemoveAt(Count - 1);
            source = rows;
        }
    }

    // The companion reports one latest manufacturing observation per pilot.
    // A quote has a price and quantity, but only a job ID proves installation.
    public sealed class Factory
    {
        public string phase { get; set; }
        public string product { get; set; }
        public string station { get; set; }
        public long job { get; set; }
        public ulong? units { get; set; }
        public long? fee_minor { get; set; }
        public long begins { get; set; }
        public long ends { get; set; }
        public string detail { get; set; }
        internal bool Same(Factory other)
        {
            return this == other || other != null && job == other.job && phase == other.phase && product == other.product
                && station == other.station && units == other.units && fee_minor == other.fee_minor
                && begins == other.begins && ends == other.ends && detail == other.detail;
        }

        public bool InProgress { get { return job > 0 && (phase == "Queued" || phase == "Building"); } }
        public bool Collectable { get { return job > 0 && phase == "Ready"; } }
        public string Stage
        {
            get {
                switch (phase) {
                    case "Building": case "Queued": case "Ready": return job > 0 ? phase : "Unverified";
                    case "Planning": case "Sourcing": case "Quoted": case "Blocked": case "Delivered": return phase;
                    default: return "Unknown";
                }
            }
        }
        public string Accent
        {
            get {
                switch (Stage) {
                    case "Ready": case "Delivered": return "#7CF2D4";
                    case "Building": case "Queued": return "#8ED7FF";
                    case "Quoted": return "#D5C0FF";
                    case "Blocked": case "Unverified": return "#FFBC8D";
                    default: return "#BDCEE3";
                }
            }
        }
        public string ItemName { get { return String.IsNullOrWhiteSpace(product) ? "Product pending" : product; } }
        public string Place { get { return String.IsNullOrWhiteSpace(station) ? "Station pending" : station; } }
        public string Fee
        {
            get {
                if (!fee_minor.HasValue || fee_minor < 0 || !(phase == "Quoted" || InProgress || Collectable || phase == "Delivered"))
                    return null;
                return (fee_minor.Value / 100m).ToString("N2", CultureInfo.InvariantCulture) + " ISK";
            }
        }
        public string Quantity
        {
            get { return units > 0 ? units.Value.ToString("N0", CultureInfo.InvariantCulture) : "\u2014"; }
        }
        public string Description
        {
            get {
                if (!String.IsNullOrWhiteSpace(detail)) return detail;
                switch (Stage) {
                    case "Ready": return "Waiting for the pilot to collect the output.";
                    case "Quoted": return "Estimated factory fee. A quote does not start a job.";
                    case "Queued": return "Waiting for the scheduled start.";
                    case "Building": return "Awaiting the next factory report.";
                    case "Delivered": return "The pilot collected the finished goods.";
                    case "Sourcing": return "Gathering supplies.";
                    case "Planning": return "Considering a production run.";
                    case "Unverified": return "Waiting for a job number.";
                    default: return "No further details reported.";
                }
            }
        }
    }

    // These presentation rows are created only while Factory is open.
    // Elapsed time is a schedule, never a completion or an inventory credit.
    public sealed class FactoryRow : INotifyPropertyChanged
    {
        public readonly int Slot;
        public readonly long Character;
        readonly bool online;
        readonly string name;
        readonly int rank;
        long time;
        public Factory Report { get; private set; }
        public FactoryRow(Pilot pilot, long observed)
        {
            Slot = pilot.slot; Character = pilot.id; online = pilot.online; name = pilot.DisplayName;
            Report = pilot.factory; time = observed; rank = Rank;
        }
        internal bool Same(Pilot pilot)
        {
            return Slot == pilot.slot && Character == pilot.id && online == pilot.online &&
                name == pilot.DisplayName && Report.Same(pilot.factory);
        }
        public event PropertyChangedEventHandler PropertyChanged;
        static readonly PropertyChangedEventArgs elapsed = new PropertyChangedEventArgs("Share");
        static readonly PropertyChangedEventArgs deadline = new PropertyChangedEventArgs("Schedule");
        internal void Advance(long at)
        {
            if (time == at) return;
            long before = time;
            time = at;
            var changed = PropertyChanged;
            if (changed == null || !Timed) return;
            changed(this, elapsed);
            if ((before < Report.begins) != (time < Report.begins) || (before < Report.ends) != (time < Report.ends))
                changed(this, deadline);
        }
        public string Operator { get { return name + (online ? "" : " (offline)"); } }
        public string Location { get { return Operator + "  \u00b7  " + Report.Place; } }
        public string Product { get { return (Report.units > 0 ? Report.Quantity + " \u00d7 " : "") + Report.ItemName; } }
        public bool Timed { get { return Report.InProgress && Report.begins > 0 && Report.ends > Report.begins && Report.ends <= 253402300799L; } }
        public double Share
        {
            get { return Timed ? Math.Max(0, Math.Min(1, (double)(time - Report.begins) / (Report.ends - Report.begins))) : 0; }
        }
        public string Schedule
        {
            get {
                if (Timed) {
                    if (time >= Report.ends) return "Due for check";
                    if (time < Report.begins) return "Starts " + Snapshot.Clock(Report.begins);
                    return "Due " + Snapshot.Clock(Report.ends);
                }
                if (Report.Collectable) return "To collect";
                if (Report.InProgress) return "Time pending";
                if (Report.phase == "Delivered") return "Collected";
                if (Report.phase == "Quoted") return Report.Fee ?? "Fee pending";
                if (Report.phase == "Blocked") return "See reason";
                return Report.job > 0 ? "See job" : "No job yet";
            }
        }
        static string Stamp(long at)
        {
            return DateTimeOffset.FromUnixTimeSeconds(at).LocalDateTime.ToString("d MMM HH:mm:ss", CultureInfo.InvariantCulture);
        }
        public string Timing
        {
            get {
                if (!Timed) return Schedule;
                return Stamp(Report.begins) + " \u2013 " + Stamp(Report.ends) + " local time\n" +
                    Elapsed + " at the last reading.";
            }
        }
        public string Elapsed
        {
            get { return Math.Floor(Share * 100).ToString("0", CultureInfo.InvariantCulture) + "% of scheduled time elapsed"; }
        }
        public string JobLabel
        {
            get { return Report.job > 0 ? "Job #" + Report.job.ToString(CultureInfo.InvariantCulture) : "No job ID"; }
        }
        public override string ToString()
        {
            string id = JobLabel;
            if (Report.Fee != null) id += "  \u00b7  " + (Report.phase == "Quoted" ? "Quote " : "Fee ") + Report.Fee;
            return Product + "  \u00b7  " + Report.Stage + "\n" + Location + "\n" + id +
                (Timed ? "\n" + Timing : "") + "\n" + Report.Description;
        }
        int Rank
        {
            get {
                switch (Report.Stage) {
                    case "Ready": return 0;
                    case "Building": return 1;
                    case "Queued": return 2;
                    case "Quoted": return 3;
                    case "Sourcing": return 4;
                    case "Planning": return 5;
                    case "Blocked": return 6;
                    case "Delivered": return 7;
                    default: return 8;
                }
            }
        }
        internal static int Compare(FactoryRow a, FactoryRow b)
        {
            int order = a.rank.CompareTo(b.rank);
            if (order == 0 && (a.rank == 1 || a.rank == 2)) order = a.Report.ends.CompareTo(b.Report.ends);
            return order != 0 ? order : a.Slot.CompareTo(b.Slot);
        }
    }

    public sealed class FactoryBook
    {
        public int Running { get; private set; }
        public int Ready { get; private set; }
        public decimal? Delivered { get; private set; }
        public decimal? Built { get; private set; }
        public readonly List<FactoryRow> Rows;
        readonly List<FactoryRow> bySlot = new List<FactoryRow>();
        public int FindPilot(FactoryRow prior)
        {
            return Rows.FindIndex(r => r.Slot == prior.Slot && r.Character == prior.Character);
        }
        internal FactoryBook(Snapshot data)
        {
            Read(data, false);
            Rows = new List<FactoryRow>(bySlot);
            Rows.Sort(FactoryRow.Compare);
        }
        // Unrelated wallet, flight and activity deltas should never rebuild
        // the factory list. Only realised scheduled rows have WPF listeners.
        public bool Refresh(Snapshot data)
        {
            if (!Read(data, true)) return false;
            foreach (FactoryRow row in bySlot) row.Advance(data.time);
            return true;
        }
        bool Read(Snapshot data, bool compare)
        {
            int index = 0;
            decimal? delivered = null, built = null;
            foreach (Pilot pilot in data.pilots) {
                if (pilot.jobs_delivered.HasValue) delivered = (delivered ?? 0) + pilot.jobs_delivered.Value;
                if (pilot.built_units.HasValue) built = (built ?? 0) + pilot.built_units.Value;
                if (pilot.factory == null) continue;
                if (compare) {
                    if (index >= bySlot.Count || !bySlot[index++].Same(pilot)) return false;
                    continue;
                }
                if (pilot.factory.InProgress) Running++;
                if (pilot.factory.Collectable) Ready++;
                bySlot.Add(new FactoryRow(pilot, data.time));
            }
            if (compare && index != bySlot.Count) return false;
            Delivered = delivered;
            Built = built;
            return true;
        }
    }

    public sealed class Progress
    {
        public int? industry { get; set; }
        public int? management { get; set; }
        public long corporation { get; set; }
        public long alliance { get; set; }
        public bool upgraded { get; set; }
    }

    public sealed class Pilot
    {
        public int slot { get; set; }
        public long id { get; set; }
        public string name { get; set; }
        public string career { get; set; }
        public string duty { get; set; }
        public string Assignment { get { return String.IsNullOrEmpty(duty) ? career : duty; } }
        public bool Temporary { get { return online && !String.IsNullOrEmpty(duty) && duty != career; } }
        public string RoleSummary { get { return Temporary ? career + " \u2192 " + duty : career; } }
        public string activity { get; set; }
        public string system { get; set; }
        public long system_id { get; set; }
        public double? x { get; set; }
        public double? y { get; set; }
        public string ship { get; set; }
        public double wallet { get; set; }
        public bool? wallet_known { get; set; }
        public double earned { get; set; }
        public double spent { get; set; }
        public long trades { get; set; }
        public long purchases { get; set; }
        public long external_buys { get; set; }
        public long sold { get; set; }
        public long ore { get; set; }
        public ulong? loot_units { get; set; }
        public ulong? npc_loot { get; set; }
        public ulong? loot_listed { get; set; }
        public ulong? loot_sold { get; set; }
        public long? loot_gross_minor { get; set; }
        public ulong? jobs_delivered { get; set; }
        public ulong? security_completed { get; set; }
        public ulong? distribution_completed { get; set; }
        public int? highest_mission { get; set; }
        public ulong? mission_lp { get; set; }
        public bool Security { get { return online && duty != null && duty.EndsWith(" Security", StringComparison.Ordinal); } }
        public bool Distribution { get { return online && duty != null && duty.EndsWith(" Distribution", StringComparison.Ordinal); } }
        public ulong? built_units { get; set; }
        public ulong? ship_losses { get; set; }
        public Factory factory { get; set; }
        public Progress progress { get; set; }
        public long? pvp_recheck_at { get; set; }
        public long? recovery_until { get; set; }
        public long? patrol_resume_at { get; set; }
        public bool? checking_pvp { get; set; }
        public bool HasChecks { get { return checking_pvp == true || pvp_recheck_at > 0 || recovery_until > 0; } }
        public bool online { get; set; }
        public bool docked { get; set; }
        public bool paused { get; set; }
        public bool recalling { get; set; }
        public Entry[] history { get; set; }
        public bool? working { get; set; }
        public int orders { get; set; }
        public bool capsule { get; set; }

        // Transient presentation state is set only on the UI thread.
        [ScriptIgnore] public Brush FillSignal { get; internal set; }
        [ScriptIgnore] public long NewFills { get; internal set; }
        // The background reader never touches a prior window's WPF state.
        // Immutable event arrays may be shared. Each new row owns its pulse.
        internal bool Unchanged;
        internal Pilot CopyReading()
        {
            Pilot copy = (Pilot)MemberwiseClone();
            copy.FillSignal = null;
            copy.NewFills = 0;
            copy.Unchanged = true;
            return copy;
        }
        public string MarketHint
        {
            get
            {
                if (NewFills == 0) return DisplayName;
                return DisplayName + "\n" + Snapshot.Money(NewFills)
                    + (NewFills == 1 ? " new market fill" : " new market fills")
                    + ". The trade may have been remote.";
            }
        }
        public string DisplayName { get { return string.IsNullOrWhiteSpace(name) ? "Pilot " + slot : name; } }
        public string Location { get { return string.IsNullOrWhiteSpace(system) ? "Unknown" : system; } }
        // A missing activity flag on an older feed is not evidence of idleness.
        public bool Idle { get { return online && !paused && !recalling && working == false; } }
        public string State
        {
            get
            {
                if (!online) return "Offline";
                if (recalling) return "Recalling";
                if (paused) return "Paused";
                return docked ? "Docked" : "In space";
            }
        }
        public string StatusLine
        {
            get
            {
                if (!online && recalling) return "Offline \u00b7 recall pending";
                if (!online && paused) return "Offline \u00b7 paused";
                if (Idle) return "Idle \u00b7 " + State;
                if (online && paused) return "Paused \u00b7 " + (docked ? "Docked" : "In space");
                return State;
            }
        }
        public string WalletText
        {
            get {
                if (wallet_known == false) return "\u2014";
                if (wallet_known == true && Math.Abs(wallet) < 1000000) return wallet.ToString("#,##0.##", CultureInfo.InvariantCulture);
                return Snapshot.Money(wallet);
            }
        }
        public string WalletHint
        {
            get
            {
                if (wallet_known == false) return "No wallet reading yet";
                return (online ? "" : "Last observed balance   ") + wallet.ToString("N2", CultureInfo.InvariantCulture) + " ISK";
            }
        }
        public string Occupation { get { return string.IsNullOrWhiteSpace(activity) ? "\u2014" : activity; } }
        public override string ToString()
        {
            return DisplayName + ", " + career + ", " + StatusLine + ", " + Occupation +
                ", " + Location + ", " + ship + ", " + (wallet_known.HasValue ? WalletHint :
                (online ? "" : "Last observed balance   ") + WalletText + " ISK");
        }
        static bool Has(string value, string word)
        {
            return value != null && value.IndexOf(word, StringComparison.OrdinalIgnoreCase) >= 0;
        }
        internal bool Matches(string word, string filter, long systemId)
        {
            if (systemId != 0 && (!online || system_id != systemId)) return false;
            if (filter == "Online" && !online || filter == "Offline" && online ||
                filter == "Active" && (!online || paused || working != true) || filter == "Idle" && !Idle ||
                filter == "In capsule" && (!online || !capsule) ||
                filter == "Recovering" && (!online || !HasChecks) ||
                filter == "Factory" && factory == null ||
                filter == "Loot listed" && !(loot_listed > 0) ||
                filter == "Security" && !Security ||
                filter == "Distribution" && !Distribution ||
                filter == "Paid missions" && !(security_completed > 0 || distribution_completed > 0) ||
                filter == "Loot sold" && !(loot_sold > 0) ||
                filter == "Trading" && (!online || (trades == 0 && orders == 0)) ||
                filter == "Paused" && !paused || filter == "Docked" && (!online || !docked) ||
                filter == "In space" && (!online || docked) || filter == "Recalling" && !recalling) return false;
            return word.Length == 0 || Has(DisplayName, word) || Has(career, word) || Has(duty, word) || Has(activity, word)
                || Has(system, word) || Has(ship, word) || Has(slot.ToString(CultureInfo.InvariantCulture), word)
                || factory != null && (Has(factory.product, word) || Has(factory.station, word) || Has(factory.phase, word));
        }
    }

    // Count online pilots exactly once. The duty can change on any trip,
    // including an income run by a scout who cannot afford a patrol.
    public sealed class DutyRow
    {
        public string Label { get; private set; }
        public string Color { get; private set; }
        public int Total { get; private set; }
        public int Flying { get; private set; }
        public int Working { get; private set; }
        public int FirstCount { get { return Working; } }
        public int SecondCount { get { return Flying; } }
        public int Covering { get; private set; }
        public double Share { get; private set; }
        internal DutyRow(string name, string color) { Label = name; Color = color; }
        internal void Add(Pilot pilot)
        {
            Total++;
            if (!pilot.docked) Flying++;
            if (pilot.working == true && !pilot.paused && !pilot.recalling) Working++;
            if (pilot.Temporary) Covering++;
        }
        internal void Finish(int online) { Share = online > 0 ? (double)Total / online : 0; }
    }

    public sealed class Duties
    {
        public readonly DutyRow[] Rows = {
            new DutyRow("Miner", "#63F0D7"), new DutyRow("Bounty hunter", "#C1ACFF"),
            new DutyRow("Trader", "#FBD388"), new DutyRow("Hauler", "#70C9FF"),
            new DutyRow("Salvager", "#A6DA92"), new DutyRow("Scout", "#FF99B0"),
            new DutyRow("Student", "#97B7FA"), new DutyRow("Other", "#A9BDCE")
        };
        public int Covering { get; private set; }
        public int Total { get; private set; }
        public bool HasAssignments { get; private set; }
        internal static int Index(Pilot p)
        {
            if (!p.online) return -1;
            switch (p.Assignment) {
                case "Miner": return 0;
                case "Bounty hunter": return 1;
                case "Trader": return 2;
                case "Hauler": return 3;
                case "Salvager": return 4;
                case "Scout": return 5;
                case "Student": return 6;
                default: return 7;
            }
        }
        internal Duties(Pilot[] pilots)
        {
            bool missions = false, other = false;
            foreach (Pilot p in pilots) {
                int index = Index(p);
                if (index < 0) continue;
                if (index == 7) {
                    if (p.Security || p.Distribution) missions = true;
                    else other = true;
                }
            }
            if (missions && !other) Rows[7] = new DutyRow("Missions", "#FFBE7B");
            foreach (Pilot p in pilots) {
                int index = Index(p);
                if (index < 0) continue;
                if (!String.IsNullOrEmpty(p.duty)) HasAssignments = true;
                if (p.Temporary) Covering++;
                Rows[index].Add(p);
                Total++;
            }
            foreach (DutyRow row in Rows) row.Finish(Total);
        }
    }

    public sealed class BalanceBand
    {
        public string Label { get; private set; }
        public string Color { get; private set; }
        public int Total { get; private set; }
        public int FirstCount { get; private set; }
        public int SecondCount { get; private set; }
        public double Share { get; private set; }
        internal BalanceBand(string label, string color) { Label = label; Color = color; }
        internal void Add(Pilot p)
        {
            Total++;
            if (p.orders > 0) FirstCount++;
            if (p.trades > 0) SecondCount++;
        }
        internal void Finish(int total) { Share = total > 0 ? (double)Total / total : 0; }
    }

    // A pilot can reach several milestones. Count each row independently,
    // with exactly the predicate used to filter the roster on a click.
    public sealed class Milestones
    {
        public readonly BalanceBand[] Rows = {
            new BalanceBand("Industry I+", "#7CEBD9"), new BalanceBand("Job in factory", "#C7B5FF"),
            new BalanceBand("Batch collected", "#B1F3BA"), new BalanceBand("Upgraded ship", "#7CBFFF"),
            new BalanceBand("Corp Mgmt I+", "#F3C47C"), new BalanceBand("Founder funds", "#F2AEE6"),
            new BalanceBand("Player corp", "#96CEFF"), new BalanceBand("In an alliance", "#CDD7F9")
        };
        public int Total { get; private set; }
        public int Corporations { get; private set; }
        public int Alliances { get; private set; }
        public double? Closest { get; private set; }
        public int Founder { get; private set; }
        internal static bool Candidate(Pilot p)
        {
            return p.progress != null && p.progress.management >= 1 && p.progress.corporation == 0 &&
                !p.capsule && p.wallet_known == true && !Double.IsNaN(p.wallet) && !Double.IsInfinity(p.wallet);
        }
        internal static bool Matches(Pilot p, int row, double reserve)
        {
            if (!p.online) return false;
            Progress g = p.progress;
            switch (row) {
                case 0: return g != null && g.industry >= 1;
                case 1: return p.factory != null && (p.factory.InProgress || p.factory.Collectable);
                case 2: return p.jobs_delivered > 0;
                case 3: return g != null && g.upgraded;
                case 4: return g != null && g.management >= 1;
                case 5: return Candidate(p) && reserve > 0 && p.wallet >= reserve;
                case 6: return g != null && g.corporation > 0;
                case 7: return g != null && g.alliance > 0;
                default: return false;
            }
        }
        internal Milestones(Snapshot frame)
        {
            HashSet<long> corps = new HashSet<long>(), alliances = new HashSet<long>();
            foreach (Pilot p in frame.pilots) {
                if (!p.online) continue;
                Total++;
                for (int i = 0; i < Rows.Length; i++)
                    if (Matches(p, i, frame.founder_reserve)) Rows[i].Add(p);
                if (p.progress == null) continue;
                if (p.progress.corporation > 0) corps.Add(p.progress.corporation);
                if (p.progress.alliance > 0) alliances.Add(p.progress.alliance);
                if (Candidate(p) && (!Closest.HasValue || Closest.Value < p.wallet)) {
                    Closest = p.wallet;
                    Founder = p.slot;
                }
            }
            Corporations = corps.Count;
            Alliances = alliances.Count;
            foreach (BalanceBand row in Rows) row.Finish(Total);
        }
    }

    // Wallets are liquid ISK as last confirmed by each pilot. Never count
    // unobserved balances as zero or infer net worth from outstanding orders.
    public sealed class Balances
    {
        public readonly BalanceBand[] Rows = {
            new BalanceBand("Under 1k", "#FFABB2"), new BalanceBand("1k to <5k", "#FFD18C"),
            new BalanceBand("5k to <10k", "#86D4FF"), new BalanceBand("10k to <25k", "#72F4D9"),
            new BalanceBand("25k to <100k", "#8DDDAC"), new BalanceBand("100k to <1m", "#C6AFFF"),
            new BalanceBand("1m or more", "#F7AAEE"), new BalanceBand("Unread", "#A9BDCE")
        };
        const int Unknown = 7;
        public int Total { get; private set; }
        public int Traded { get; private set; }
        public int WithOrders { get; private set; }
        public double? Median { get; private set; }
        public double Available { get; private set; }
        internal static int Index(Pilot p)
        {
            if (!p.online) return -1;
            double isk = p.wallet;
            if (p.wallet_known == false || Double.IsNaN(isk) || Double.IsInfinity(isk)) return Unknown;
            if (isk < 1000) return 0;
            if (isk < 5000) return 1;
            if (isk < 10000) return 2;
            if (isk < 25000) return 3;
            if (isk < 100000) return 4;
            return isk < 1000000 ? 5 : 6;
        }
        internal Balances(Pilot[] pilots)
        {
            double[] observed = new double[pilots.Length];
            int n = 0;
            foreach (Pilot p in pilots) {
                int index = Index(p);
                if (index < 0) continue;
                Rows[index].Add(p);
                Total++;
                if (p.orders > 0) WithOrders++;
                if (p.trades > 0) Traded++;
                if (index == Unknown) continue;
                Available += p.wallet;
                observed[n++] = p.wallet;
            }
            foreach (BalanceBand row in Rows) row.Finish(Total);
            if (n == 0) return;
            Array.Sort(observed, 0, n);
            Median = (observed[(n - 1) / 2] + observed[n / 2]) * 0.5;
        }
    }

    // Keep virtualized containers as pilots sign in, dock or leave a filter.
    public sealed class Roster : ObservableCollection<Pilot>
    {
        long revision;
        public Roster(Pilot[] rows, long revision) : base(rows) { this.revision = revision; }
        public bool ApplyDelta(Snapshot frame, Pilot[] rows)
        {
            if (frame.baseline == 0 || frame.baseline != revision) return false;
            // Live readings and their filtered subsets are ordered by slot.
            // Count insertions and removals before notifying WPF. For a big
            // transition (e.g. Pause all) a single rebind costs less.
            const int editLimit = 128;
            int old = 0, next = 0, edits = 0;
            while (old < Count && next < rows.Length)
            {
                int a = this[old].slot, b = rows[next].slot;
                if (a != b && ++edits > editLimit) return false;
                if (a <= b) old++;
                if (b <= a) next++;
            }
            if (edits + (Count - old) + (rows.Length - next) > editLimit) return false;
            for (int i = 0; i < rows.Length; ++i)
            {
                while (i < Count && this[i].slot < rows[i].slot) RemoveAt(i);
                if (i == Count || this[i].slot > rows[i].slot) Insert(i, rows[i]);
                // Retire a prior fill hint even when the pilot did not change.
                else if (!rows[i].Unchanged || this[i].NewFills != 0) this[i] = rows[i];
            }
            while (Count > rows.Length) RemoveAt(Count - 1);
            revision = frame.revision;
            return true;
        }
    }

    internal sealed class Location
    {
        public long Id;
        public string Name;
        public Point Position;
        public int Count, Flying;
        public long NewFills;
        public Location(Pilot p)
        {
            Id = p.system_id;
            Name = string.IsNullOrWhiteSpace(p.system) ? "System " + Id : p.system;
            Position = new Point(p.x.Value, p.y.Value);
        }
    }

    public sealed class CapacityRecord
    {
        public long time { get; set; }
        public int online { get; set; }
        public int active { get; set; }
        public int systems { get; set; }
        public int busy { get; set; }
        public long available_mib { get; set; }
        public long p99_ms { get; set; }
        public long? response_p99_ms { get; set; }
        public long? queue_p99_ms { get; set; }
        public FlightStats flight { get; set; }
    }
    public sealed class CapacityReading
    {
        public bool grouped { get; set; }
        public bool automatic { get; set; }
        public string waiting { get; set; }
        public long seconds { get; set; }
        public long required { get; set; }
        public int peak_cpu { get; set; }
        public long worst_p99 { get; set; }
        public ulong? station_wait_ms { get; set; }
        public long min_free { get; set; }
        public int visited { get; set; }
        public CapacityRecord grouped_record { get; set; }
        public CapacityRecord spread_record { get; set; }
    }

    public sealed class TravelTiming
    {
        public long? attempts { get; set; }
        public long? busy { get; set; }
        public long? over_5s { get; set; }
        public long? worst_ms { get; set; }

        internal string Line(string label)
        {
            if (attempts == 0) return label + "   No attempts";
            if (!(attempts > 0 && busy >= 0 && busy <= attempts && over_5s >= 0 &&
                over_5s <= attempts && worst_ms > 0)) return label + "   Unavailable";
            return string.Format(CultureInfo.InvariantCulture,
                "{0}   {1:N0} attempts   \u00b7   {2:N0} busy   \u00b7   {3:N0} over 5 s   \u00b7   max {4:N0} ms",
                label, attempts, busy, over_5s, worst_ms);
        }
    }

    public sealed class Travel
    {
        public TravelTiming jump { get; set; }
        public TravelTiming dock { get; set; }
        public TravelTiming undock { get; set; }

        public string Details
        {
            get {
                if (jump == null || dock == null || undock == null) return "";
                return jump.Line("Gates") + "\n" + dock.Line("Docking") + "\n" + undock.Line("Undocking") +
                    "\nIncludes normal game delays. Busy counts explicit server refusals.";
            }
        }
    }

    // Individual requests in the rolling window. The 150 ms counts and
    // the measured p99 are different quantities.
    public sealed class RecentLatency
    {
        public Travel travel { get; set; }
        public int seconds { get; set; }
        public long? calls { get; set; }
        public long? late_calls { get; set; }
        public long? p99_ms { get; set; }
        public long? station_requests { get; set; }
        public long? late_station { get; set; }
        public long? station_wait_ms { get; set; }

        static bool Valid(long? total, long? late) { return total > 0 && late >= 0 && late <= total; }
        internal static string Share(long? total, long? late, bool showThreshold = false)
        {
            if (!Valid(total, late)) return "\u2014";
            if (late == 0) return "100%";
            if (late == total) return "0%";
            decimal pct = Math.Round(100m * (total.Value - late.Value) / total.Value, 1, MidpointRounding.AwayFromZero);
            // Even a single slow request must remain visible after rounding.
            if (pct == 100) return ">99.9%";
            if (pct == 0) return "<0.1%";
            if (showThreshold && pct == 99 && 100m * late.Value > total.Value) return "<99%";
            return pct.ToString("0.#", CultureInfo.InvariantCulture) + "%";
        }
        public string ServerShare { get { return Share(calls, late_calls); } }
        public string QueueShare { get { return Share(station_requests, late_station); } }
        public bool HasSamples
        {
            get { return seconds > 0 && (Valid(calls, late_calls) || Valid(station_requests, late_station)); }
        }

        static string Detail(string label, long? total, long? late, long? p99)
        {
            if (total == 0) return label + "   No samples";
            string share = Share(total, late);
            if (share == "\u2014") return label + "   Unavailable";
            string time = p99 > 0 ? p99.Value.ToString("N0", CultureInfo.InvariantCulture) + " ms" : "\u2014";
            return string.Format(CultureInfo.InvariantCulture,
                "{0}   {1} within 150 ms   \u00b7   p99 {2}\n{3:N0} of {4:N0} at or below 150 ms   \u00b7   {5:N0} slower",
                label, share, time, total - late, total, late);
        }
        public string Details
        {
            get {
                return Detail("Server round trips", calls, late_calls, p99_ms) + "\n\n" +
                    Detail("Local station queue", station_requests, late_station, station_wait_ms) +
                    (travel == null || travel.Details == "" ? "" : "\n\n" + travel.Details) +
                    "\n\nEach request counts once. The four-minute record checks each interval separately.";
            }
        }
    }

    // Totals cover every player on the server during the observed intervals.
    // A total p99 is the highest reported interval p99, never an average.
    public class FlightStats
    {
        public long? duration_ms { get; set; }
        public long? ticks { get; set; }
        public long? pilot_ticks { get; set; }
        public long? over_50 { get; set; }
        public long? over_100 { get; set; }
        public long? slow_pilot_ticks { get; set; }
        public long? missed { get; set; }
        public long? p99_ms { get; set; }
        public long? worst_ms { get; set; }
        public long? work_p99_ms { get; set; }
        public long? cycles { get; set; }
        public long? ore { get; set; }
        public long? hits_on_npcs { get; set; }
        public long? hits_by_npcs { get; set; }
        public long? pvp_hits { get; set; }
        public long? npc_kills { get; set; }

        public string SystemShare { get { return RecentLatency.Share(ticks, over_50, true); } }
        public string PilotShare { get { return RecentLatency.Share(pilot_ticks, slow_pilot_ticks, true); } }
        public string SystemTiming { get { return Band(ticks, over_50); } }
        public string PilotTiming { get { return Band(pilot_ticks, slow_pilot_ticks); } }
        static string Band(long? total, long? late)
        {
            if (!(total > 0 && late >= 0 && late <= total)) return null;
            return 100m * late.Value <= total.Value ? "OnTime" : "BelowTarget";
        }
        public long? Hits
        {
            get {
                if (!(hits_on_npcs >= 0 && hits_by_npcs >= 0 && pvp_hits >= 0)) return null;
                decimal sum = (decimal)hits_on_npcs.Value + hits_by_npcs.Value + pvp_hits.Value;
                return sum <= long.MaxValue ? (long?)sum : null;
            }
        }
        internal static string Number(long? n, string unit = "")
        {
            return n >= 0 ? n.Value.ToString("N0", CultureInfo.InvariantCulture) + unit : "\u2014";
        }
        protected string Ms(long? n) { return ticks > 0 ? Number(n, " ms") : "\u2014"; }
        static string ShareDetail(long? all, long? late)
        {
            if (all == 0) return "No samples";
            if (!(all > 0 && late >= 0 && late <= all)) return "Unavailable";
            return Number(all - late) + " of " + Number(all) + " within 50 ms";
        }
        public string TimingDetails
        {
            get {
                return "Occupied system ticks   " + ShareDetail(ticks, over_50) +
                    "\nPilot ticks   " + ShareDetail(pilot_ticks, slow_pilot_ticks) +
                    "\nA system updates once a second. Each pilot in space there counts once." +
                    "\nAn 80 ms delay with 100 pilots adds 1 slow system tick and 100 slow pilot ticks." +
                    "\nThe target for each percentage is at least 99%. These times cover server simulation only." +
                    "\n\nOver 100 ms   " + Number(over_100) + "    One-second deadlines missed   " + Number(missed) +
                    "\nHighest interval p99    Finish " + Ms(p99_ms) + "    Work " + Ms(work_p99_ms) +
                    "\nSlowest finish   " + Ms(worst_ms) + " from its scheduled start.";
            }
        }
        public string WorkDetails
        {
            get {
                return "Mining   " + Number(cycles) + " successful cycles    " + Number(ore) + " ore units added to cargo" +
                    "\nHits on NPCs   " + Number(hits_on_npcs) + "    Hits by NPCs   " + Number(hits_by_npcs) +
                    "\nHits between players   " + Number(pvp_hits) + "    NPCs destroyed   " + Number(npc_kills) +
                    "\nOnly hits that dealt damage count. Includes human players and bots.";
            }
        }
    }

    public sealed class TickFrame : FlightStats
    {
        public long? database_bytes { get; set; }
        public long? journal_bytes { get; set; }
        public long? storage_total_bytes { get; set; }

        // Rates use the actual length of this server sample, including
        // irregular intervals. A missing counter must stay a gap.
        long? WriteRate(long? bytes)
        {
            if (!(bytes >= 0 && duration_ms > 0)) return null;
            decimal rate = 1000m * bytes.Value / duration_ms.Value;
            return rate > long.MaxValue ? (long?)null : (long)decimal.Round(rate);
        }
        static string Bytes(long? bytes)
        {
            if (!(bytes >= 0)) return "\u2014";
            string[] unit = { "B", "KiB", "MiB", "GiB", "TiB" };
            decimal n = bytes.Value;
            int step = 0;
            while (n >= 1024 && step < unit.Length - 1) { n /= 1024; step++; }
            return n.ToString(step == 0 ? "N0" : "0.##", CultureInfo.InvariantCulture) + " " + unit[step];
        }
        public string WriteDetail
        {
            get {
                if (!(database_bytes >= 0 && journal_bytes >= 0 && duration_ms > 0))
                    return "Server write counters unavailable";
                return "Database   " + Bytes(WriteRate(database_bytes)) + "/s    Journal   " + Bytes(WriteRate(journal_bytes)) + "/s"
                    + "\nIn this interval   " + Bytes(database_bytes) + " database   " + Bytes(journal_bytes) + " journal"
                    + "\nSince server start   " + Bytes(storage_total_bytes)
                    + "\nSQLite writes requested by the server. Windows can combine writes."
                    + "\nExcludes other apps, network traffic and logs. These byte counts do not measure drive wear.";
            }
        }
        internal static string RateLabel(long? bytes) { return bytes.HasValue ? Bytes(bytes) + "/s" : "\u2014"; }
        public long sequence { get; set; }
        public long end_ms { get; set; }
        public long? empty_ticks { get; set; }
        public long? busiest { get; set; }
        public long? p50_ms { get; set; }
        public long? p95_ms { get; set; }
        public long? worst_system { get; set; }
        public long? start_p99_ms { get; set; }
        public long? start_max_ms { get; set; }
        public long? work_max_ms { get; set; }
        public long? late_starts { get; set; }
        public bool Usable { get { return sequence > 0 && end_ms > 0 && end_ms < 253402300800000L && duration_ms > 0; } }
        public bool Irregular { get { return duration_ms < 4000 || duration_ms > 7500; } }
        public string Clock { get { return Snapshot.Clock(end_ms / 1000); } }
        internal long? Reading(string mode, bool first)
        {
            if (mode == "Writes") return WriteRate(first ? database_bytes : journal_bytes);
            if (mode == "Activity") return first ? cycles : Hits;
            if (!(ticks > 0)) return null;
            if (mode == "Phases") return first ? start_p99_ms : work_p99_ms;
            return first ? p99_ms : worst_ms;
        }
        internal string Detail(string system)
        {
            string title = Clock + "    " + Number(duration_ms, " ms") + " interval" + (Irregular ? "    Irregular duration" : "");
            string counts = "\nOccupied ticks   " + Number(ticks) + "    Empty   " + Number(empty_ticks) +
                "    Pilot ticks   " + Number(pilot_ticks) + "    Busiest system   " + Number(busiest) + " pilots";
            string timing = !(ticks > 0) ? (ticks == 0 ? "\nNo occupied ticks" : "\nTiming unavailable") :
                "\n\nFinish from scheduled start    p50 " + Ms(p50_ms) + "    p95 " + Ms(p95_ms) + "    p99 " + Ms(p99_ms) +
                "\nSlowest finish   " + Ms(worst_ms) + (String.IsNullOrEmpty(system) ? "" : "    " + system) +
                "\nWake lag    p99 " + Ms(start_p99_ms) + "    Maximum " + Ms(start_max_ms) +
                "\nWork time    p99 " + Ms(work_p99_ms) + "    Maximum " + Ms(work_max_ms) +
                "\nWake and work percentiles can come from different ticks." +
                "\n\nOver 50 ms   " + Number(over_50) + " ticks    " + Number(slow_pilot_ticks) +
                " pilot ticks    Over 100 ms   " + Number(over_100) + " ticks" +
                "\nMissed deadlines   " + Number(missed) + "    Already late at wake   " + Number(late_starts);
            return title + counts + timing + "\n\n" + WorkDetails;
        }
    }

    public sealed class SimulationReport
    {
        public TickFrame latest { get; set; }
        public FlightStats totals { get; set; }
        public long? lost_intervals { get; set; }
        public bool Available { get { return latest != null && latest.Usable; } }
        public bool Current(long now) { return Available && now > 0 && Math.Abs(latest.end_ms / 1000 - now) <= 12; }
    }

    public sealed class Resident
    {
        public long? pilots_mib { get; set; }
        public long? server_mib { get; set; }

        public static string Describe(long? pilots, long? server)
        {
            if (!(pilots > 0 && server > 0)) return "Process RAM unavailable";
            return "Private RAM    Bots " + Snapshot.Money(pilots.Value) + " MiB    Server "
                + Snapshot.Money(server.Value) + " MiB\nExcludes the market service and this dashboard.";
        }
    }

    public sealed class LoadPeriods
    {
        public long?[][] hour { get; set; }
        public long?[][] night { get; set; }
        public bool Available {
            get { return hour != null && night != null && hour.Length > 0 && night.Length > 0
                && hour.Length <= 60 && night.Length <= 60; }
        }
    }

    public sealed class Snapshot
    {
        public CapacityReading capacity { get; set; }
        public RecentLatency recent { get; set; }
        public Travel travel { get; set; }
        public SimulationReport simulation { get; set; }
        public TickFrame[] tick_history { get; set; }
        public bool ReportsTiming
        {
            get {
                return simulation != null || tick_history != null || capacity != null &&
                    ((capacity.grouped_record != null && capacity.grouped_record.flight != null) ||
                     (capacity.spread_record != null && capacity.spread_record.flight != null));
            }
        }
        public long?[][] load_history { get; set; }
        public LoadPeriods periods { get; set; }
        public Resident resident { get; set; }
        public long?[][] resident_history { get; set; }
        public bool HasRamHistory
        {
            get {
                return resident_history != null && resident_history.Length <= 60
                    && Array.Exists(resident_history, ValidRam);
            }
        }
        public string RamDetail
        {
            get {
                return resident == null ? "" : Resident.Describe(resident.pilots_mib, resident.server_mib);
            }
        }
        static bool ValidRam(long?[] row)
        {
            return row != null && row.Length == 3 && row[0] > 0 && row[1] > 0 && row[2] > 0;
        }
        // Preserve the original ten- and eleven-field feeds. A missing
        // query leaves a gap at that timestamp, even in a roster delta.
        public long?[][] LoadReadings()
        {
            if (load_history == null || !HasRamHistory) return load_history;
            var byTime = new Dictionary<long,long?[]>();
            foreach (var row in resident_history) {
                if (ValidRam(row)) byTime[row[0].Value] = row;
            }
            int length = Math.Min(60, load_history.Length);
            var result = new long?[length][];
            for (int i = 0; i < length; i++) {
                var sample = load_history[load_history.Length - length + i];
                result[i] = sample;
                long?[] memory;
                if (sample == null || sample.Length != 11 || !sample[0].HasValue
                    || !byTime.TryGetValue(sample[0].Value, out memory)) continue;
                var combined = new long?[13];
                sample.CopyTo(combined, 0);
                combined[11] = memory[1];
                combined[12] = memory[2];
                result[i] = combined;
            }
            return result;
        }
        public int? disk_busy { get; set; }
        public string disk_volume { get; set; }
        public bool HasDiskHistory
        {
            get { return load_history != null && Array.Exists(load_history, row => row != null && row.Length == 11); }
        }
        public string VolumeLetter
        {
            get {
                string value = disk_volume;
                if (value == null || value.Length != 2 || value[1] != ':') return "";
                char letter = char.ToUpperInvariant(value[0]);
                return letter >= 'A' && letter <= 'Z' ? letter + ":" : "";
            }
        }
        public static string DiskReading(string volume, long? busy)
        {
            string label = String.IsNullOrEmpty(volume) ? "Database volume" : "Database volume " + volume;
            return label + "   " + (busy >= 0 && busy <= 100 ? busy + "% busy" : "Activity unavailable")
                + "\nWindows measures activity from all apps on this volume.";
        }
        public string DiskDetail
        {
            get {
                string detail = DiskReading(VolumeLetter, disk_busy);
                return simulation != null && simulation.Available && simulation.latest.database_bytes.HasValue
                    ? detail + "\n\n" + simulation.latest.WriteDetail : detail;
            }
        }
        public long errors { get; set; }
        public int version { get; set; }
        public double corporation_fee { get; set; }
        public double founder_reserve { get; set; }
        public bool enabled { get; set; }
        public bool running { get; set; }
        public int? preparation { get; set; }
        public long time { get; set; }
        public long started { get; set; }
        public string message { get; set; }
        public bool paused { get; set; }
        public int target { get; set; }
        public int? manual_min { get; set; }
        public int? manual_max { get; set; }
        // Only a manager that supports both decreases and guarded updates
        // publishes both limits. Allocated slots are not the live minimum.
        [ScriptIgnore] public bool HasManualTarget
        {
            get {
                return enabled && running && started > 0 && started <= time && time <= 253402300799L &&
                    (capacity == null || !capacity.automatic) && manual_min >= 1 && manual_max <= 9999 &&
                    target >= manual_min && target <= manual_max;
            }
        }
        public int? ReadTarget(string text)
        {
            // Match the display's optional comma, never accept signs,
            // decimal points, exponents or partially parsed pasted text.
            if (!HasManualTarget || String.IsNullOrEmpty(text) || text.Length > 5 || text[0] == '0') return null;
            if (text.Length == 5 && text[1] == ',') text = text.Remove(1, 1);
            int value = 0;
            foreach (char c in text) {
                if (c < '0' || c > '9') return null;
                value = value * 10 + c - '0';
            }
            return value >= manual_min && value <= manual_max ? (int?)value : null;
        }
        public int online { get; set; }
        public int active { get; set; }
        public int in_space { get; set; }
        public int systems { get; set; }
        public int cpu { get; set; }
        public long available_mib { get; set; }
        public double p99_ms { get; set; }
        public long? calls { get; set; }
        public double earned { get; set; }
        public double spent { get; set; }
        public long trades { get; set; }
        public long purchases { get; set; }
        public long external_buys { get; set; }
        public long sold { get; set; }
        public long ore { get; set; }
        public bool ai { get; set; }
        public bool ai_paused { get; set; }
        public bool? ai_budget_known { get; set; }
        public double ai_spent { get; set; }
        public bool ai_limited { get; set; }
        public long ai_calls { get; set; }
        public long ai_choices { get; set; }
        public long ai_applied { get; set; }
        public int daily_cents { get; set; }
        public long revision { get; set; }
        public long baseline { get; set; }
        public int slots { get; set; }
        public Pilot[] pilots { get; set; }
        public Entry[] events { get; set; }
        public Receipt[] market { get; set; }
        public PriceSeries[] prices { get; set; }
        public MarketBoard board { get; set; }
        public int open_orders { get; set; }
        public int? capsules { get; set; }
        // Older companions have no flight counters. An absent value must
        // never read as "no losses" or "no income".
        public ulong? jumps { get; set; }
        public ulong? dockings { get; set; }
        public ulong? ship_losses { get; set; }
        public ulong? bounty_payments { get; set; }
        public double? bounty_isk { get; set; }
        [ScriptIgnore] public bool HasFleetReadings
        {
            get { return jumps.HasValue || dockings.HasValue || ship_losses.HasValue || LootUnits.HasValue ||
                         bounty_payments.HasValue || bounty_isk.HasValue; }
        }
        public int IdleCapsules { get; private set; }
        public int PausedCapsules { get; private set; }
        public int ReportedCapsules { get; private set; }
        public bool HasFactory { get; private set; }
        public bool HasProgress { get; private set; }
        public bool HasRecovery { get; private set; }
        public decimal? LootUnits { get; private set; }
        public decimal? NpcLoot { get; private set; }
        public decimal? SecurityPaid { get; private set; }
        public decimal DistributionPaid { get; private set; }
        public decimal MissionLP { get; private set; }
        public int HighestMission { get; private set; }
        public decimal LootListed { get; private set; }
        public decimal LootSold { get; private set; }
        public decimal LootGrossMinor { get; private set; }

        readonly Dictionary<int, Pilot> bySlot = new Dictionary<int, Pilot>();
        internal readonly Dictionary<long, Location> Places = new Dictionary<long, Location>();
        public int RecallingCount { get; private set; }
        public int OfflineRecalls { get; private set; }
        public int HeldCount { get; private set; }
        public int PausedCount { get; private set; }
        public bool AllHeld { get { return online > 0 && HeldCount == online && RecallingCount == 0; } }
        public long NewFills { get; private set; }
        internal Pen FillRing;
        SolidColorBrush signal;
        AnimationClock fade;

        // One finite clock and one brush for a whole update. Recycled rows,
        // detail panes and map markers all see the same point in the pulse.
        void BeginSignal()
        {
            signal = new SolidColorBrush(Color.FromRgb(255, 201, 115)) { Opacity = 0 };
            FillRing = new Pen(signal, 1.85);
            var pulse = new DoubleAnimationUsingKeyFrames { FillBehavior = FillBehavior.Stop };
            pulse.KeyFrames.Add(new LinearDoubleKeyFrame(0, KeyTime.FromTimeSpan(TimeSpan.Zero)));
            pulse.KeyFrames.Add(new LinearDoubleKeyFrame(.95, KeyTime.FromTimeSpan(TimeSpan.FromMilliseconds(190))));
            pulse.KeyFrames.Add(new LinearDoubleKeyFrame(.86, KeyTime.FromTimeSpan(TimeSpan.FromMilliseconds(420))));
            pulse.KeyFrames.Add(new LinearDoubleKeyFrame(0, KeyTime.FromTimeSpan(TimeSpan.FromMilliseconds(1290))));
            Timeline.SetDesiredFrameRate(pulse, 24);
            fade = pulse.CreateClock();
            signal.ApplyAnimationClock(Brush.OpacityProperty, fade);
        }
        public void StopSignal()
        {
            if (signal == null) return;
            signal.ApplyAnimationClock(Brush.OpacityProperty, null);
            fade.Controller.Remove();
            fade = null; signal = null; FillRing = null;
        }
        public void ObserveTrades(Snapshot prior, bool motion)
        {
            StopSignal();
            NewFills = 0;
            bool continuous = prior != null && prior.enabled && prior.running && enabled && running
                && started > 0 && started == prior.started && time > prior.time && time - prior.time <= 9;
            foreach (Location place in Places.Values) place.NewFills = 0;
            foreach (Pilot pilot in pilots) {
                pilot.FillSignal = null;
                pilot.NewFills = 0;
                if (!continuous || pilot.id <= 0) continue;
                Pilot before = prior.GetPilot(pilot.slot);
                if (before == null || before.id != pilot.id || pilot.trades <= before.trades) continue;
                pilot.NewFills = pilot.trades - before.trades;
                NewFills += pilot.NewFills;
                // The marker follows the pilot's reported position. The market
                // order may have filled at an entirely different station.
                Location place;
                if (pilot.online && Places.TryGetValue(pilot.system_id, out place)) place.NewFills += pilot.NewFills;
                if (!motion) continue;
                if (signal == null) BeginSignal();
                pilot.FillSignal = signal;
            }
        }
        public Pilot GetPilot(int slot)
        {
            Pilot value;
            return bySlot.TryGetValue(slot, out value) ? value : null;
        }
        public string SystemName(long id)
        {
            Location value;
            return Places.TryGetValue(id, out value) ? value.Name : "";
        }
        public Duties Assignments() { return new Duties(pilots); }
        public Balances Wallets() { return new Balances(pilots); }
        public Milestones ProgressReport() { return new Milestones(this); }
        public Pilot[] FilterProgress(string search, string status, long system, int row)
        {
            if (row < 0) return Filter(search, status, system);
            string word = (search ?? "").Trim();
            return Array.FindAll(pilots, p => Milestones.Matches(p, row, founder_reserve) && p.Matches(word, status, system));
        }
        public FactoryBook Factories() { return new FactoryBook(this); }
        public Pilot[] FilterBalance(string search, string status, long system, int band)
        {
            if (band < 0) return Filter(search, status, system);
            string word = (search ?? "").Trim();
            return Array.FindAll(pilots, p => Balances.Index(p) == band && p.Matches(word, status, system));
        }
        public Pilot[] FilterDuty(string search, string status, long system, int duty)
        {
            if (duty < 0) return Filter(search, status, system);
            string word = (search ?? "").Trim();
            return Array.FindAll(pilots, p => Duties.Index(p) == duty && p.Matches(word, status, system));
        }
        public Pilot[] Filter(string search, string status, long system)
        {
            string word = (search ?? "").Trim();
            if (word.Length == 0 && system == 0 && status == "All statuses") return pilots;
            return Array.FindAll(pilots, p => p.Matches(word, status, system));
        }
        public static string Clock(long seconds)
        {
            if (seconds <= 0 || seconds > 253402300799L) return "\u2014";
            return DateTimeOffset.FromUnixTimeSeconds(seconds).LocalDateTime.ToString("HH:mm:ss", CultureInfo.InvariantCulture);
        }
        public static string Money(double amount)
        {
            return amount.ToString("N0", CultureInfo.InvariantCulture);
        }
        public static Snapshot Decode(string json) { return Merge(json, null); }
        public static Snapshot Merge(string json, Snapshot previous)
        {
            var reader = new JavaScriptSerializer { MaxJsonLength = 64 * 1024 * 1024, RecursionLimit = 24 };
            var data = reader.Deserialize<Snapshot>(json);
            if (data == null || data.version != 1 || data.time <= 0 || data.pilots == null || data.events == null)
                throw new InvalidDataException("Unrecognised monitor data.");
            if (data.revision != 0)
            {
                if (data.slots < 0 || data.slots > 9999 || data.baseline < 0 || data.baseline >= data.revision)
                    throw new InvalidDataException("Invalid live reading.");
                if (data.baseline != 0 && (previous == null || previous.revision != data.baseline
                    || previous.started != data.started || previous.slots > data.slots))
                    throw new InvalidDataException("The pilot manager restarted.");
                Pilot[] current = new Pilot[data.slots];
                foreach (Pilot change in data.pilots)
                {
                    if (change == null || change.slot < 1 || change.slot > data.slots || current[change.slot-1] != null)
                        throw new InvalidDataException("Invalid update slot.");
                    current[change.slot-1] = change;
                }
                if (data.baseline != 0)
                    for (int i = 0; i < previous.slots; i++)
                        if (current[i] == null) current[i] = previous.pilots[i].CopyReading();
                data.pilots = current;
            }
            foreach (Pilot pilot in data.pilots)
            {
                if (pilot == null || pilot.slot < 1 || data.bySlot.ContainsKey(pilot.slot))
                    throw new InvalidDataException("Invalid pilot slot.");
                data.bySlot.Add(pilot.slot, pilot);
                data.HasFactory |= pilot.factory != null || pilot.jobs_delivered.HasValue || pilot.built_units.HasValue;
                data.HasProgress |= pilot.progress != null;
                data.HasRecovery |= pilot.checking_pvp.HasValue || pilot.pvp_recheck_at.HasValue || pilot.recovery_until.HasValue;
                if (pilot.loot_units.HasValue) data.LootUnits = (data.LootUnits ?? 0) + pilot.loot_units.Value;
                if (pilot.security_completed.HasValue || pilot.distribution_completed.HasValue) {
                    data.SecurityPaid = (data.SecurityPaid ?? 0) + (pilot.security_completed ?? 0);
                    data.DistributionPaid += pilot.distribution_completed ?? 0;
                    data.MissionLP += pilot.mission_lp ?? 0;
                    data.HighestMission = Math.Max(data.HighestMission, pilot.highest_mission ?? 0);
                }
                if (pilot.npc_loot.HasValue) {
                    data.NpcLoot = (data.NpcLoot ?? 0) + pilot.npc_loot.Value;
                    data.LootListed += pilot.loot_listed ?? 0;
                    data.LootSold += pilot.loot_sold ?? 0;
                    data.LootGrossMinor += pilot.loot_gross_minor ?? 0;
                }
                if (pilot.online && pilot.capsule)
                {
                    if (pilot.working.HasValue || pilot.paused || pilot.recalling) data.ReportedCapsules++;
                    if (pilot.Idle) data.IdleCapsules++;
                    if (pilot.paused) data.PausedCapsules++;
                }
                if (pilot.recalling) {
                    data.RecallingCount++;
                    if (!pilot.online) data.OfflineRecalls++;
                } else if (pilot.paused) {
                    data.PausedCount++;
                    if (pilot.online && pilot.docked) data.HeldCount++;
                }
                if (!pilot.online || pilot.system_id <= 0 || !pilot.x.HasValue || !pilot.y.HasValue
                    || double.IsNaN(pilot.x.Value) || double.IsNaN(pilot.y.Value)
                    || double.IsInfinity(pilot.x.Value) || double.IsInfinity(pilot.y.Value)) continue;
                Location place;
                if (!data.Places.TryGetValue(pilot.system_id, out place))
                {
                    place = new Location(pilot);
                    data.Places.Add(place.Id, place);
                }
                place.Count++;
                if (!pilot.docked) place.Flying++;
            }
            data.market = data.LinkTrades(data.market, false, false);
            data.prices = PriceSeries.Read(data.prices,
                previous != null && previous.started == data.started ? previous.prices : null);
            // An omitted board in a delta is unchanged. It can still be bound
            // on the UI thread, so reuse it without mutating any of its rows.
            if (data.board == null && data.baseline != 0 && previous != null)
                data.board = previous.board;
            else {
                if (data.board == null) data.board = new MarketBoard();
                data.board.offers = data.LinkTrades(data.board.offers, true, false);
                data.board.stock = data.LinkTrades(data.board.stock, false, true);
            }
            return data;
        }
        private Receipt[] LinkTrades(Receipt[] rows, bool standing, bool stored)
        {
            if (rows == null) return new Receipt[0];
            if (rows.Length > 128) throw new InvalidDataException("Unexpected market page size.");
            foreach (Receipt line in rows)
            {
                if (line == null || line.quantity < 1 || (!stored && !(line.price > 0)) ||
                    !bySlot.ContainsKey(line.slot) || ((standing || stored) && string.IsNullOrWhiteSpace(line.location)))
                    throw new InvalidDataException("Invalid market observation.");
                line.PilotName = bySlot[line.slot].DisplayName;
                line.Standing = standing;
                line.Stored = stored;
            }
            return rows;
        }
    }

    // One hidden monitor, one pending line read, and at most one submitted
    // control process. No polling thread. Dispose on hide, refresh and exit.
    public sealed class Monitor : IDisposable
    {
        [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr context);
        public static void UsePerMonitorDpi()
        {
            try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch (EntryPointNotFoundException) { }
        }
        readonly string program, root;
        readonly Dispatcher ui;
        readonly Action<Snapshot, string> report;
        readonly CancellationTokenSource stop = new CancellationTokenSource();
        Process monitor, command;
        volatile bool closed;

        public Monitor(string path, string project, Dispatcher dispatcher, Action<Snapshot, string> receive)
        {
            program = path; root = project; ui = dispatcher; report = receive;
        }
        Process Launch(string args)
        {
            var info = new ProcessStartInfo(program, args) {
                WorkingDirectory = root, CreateNoWindow = true, UseShellExecute = false,
                RedirectStandardOutput = true, RedirectStandardError = true,
                StandardOutputEncoding = Encoding.UTF8, StandardErrorEncoding = Encoding.UTF8
            };
            var process = new Process { StartInfo = info };
            try
            {
                process.Start();
                process.BeginErrorReadLine();
                return process;
            }
            catch { Close(process); throw; }
        }
        public void Start()
        {
            monitor = Launch("monitor --changes");
            var stream = monitor.StandardOutput;
            var cancellation = stop.Token;
            Task.Run(() => Read(stream, cancellation));
        }
        async Task Read(StreamReader stream, CancellationToken cancellation)
        {
            string failure = "The monitor disconnected.";
            Snapshot previous = null;
            try
            {
                while (!cancellation.IsCancellationRequested)
                {
                    Task<string> line = stream.ReadLineAsync();
                    using (var limit = CancellationTokenSource.CreateLinkedTokenSource(cancellation))
                    {
                        // Three seconds between readings, plus at most two
                        // six-second observations and a short reconnect.
                        if (await Task.WhenAny(line, Task.Delay(18000, limit.Token)).ConfigureAwait(false) != line) {
                            failure = "No update from the monitor for 18 seconds.";
                            break;
                        }
                        limit.Cancel();
                    }
                    string json = await line.ConfigureAwait(false);
                    if (json == null) break;
                    Snapshot next = Snapshot.Merge(json, previous);
                    previous = next;
                    if (closed) return;
                    // Wait for the UI to consume this frame before requesting another.
                    await ui.InvokeAsync(() => { if (!closed) report(next, ""); }, DispatcherPriority.Background).Task.ConfigureAwait(false);
                }
            }
            catch (Exception) { failure = "Could not read the pilot monitor."; }
            if (!closed && !ui.HasShutdownStarted) {
                await ui.InvokeAsync(() => { if (!closed) report(null, failure); }).Task.ConfigureAwait(false);
            }
        }
        public static string ControlArguments(string action, int slot)
        {
            if ((action != "pause" && action != "resume" && action != "recall" && action != "stop-ai")
                || slot < 0 || (action == "stop-ai" && slot != 0)) throw new ArgumentException("Invalid command.");
            return "control " + action + (slot == 0 ? "" : " --slot " + slot.ToString(CultureInfo.InvariantCulture));
        }
        public void Control(string action, int slot, Action<bool> sent)
        {
            Submit(ControlArguments(action, slot), sent);
        }
        public static string AdmitArguments(Snapshot frame, int count)
        {
            if (frame == null || !frame.HasManualTarget || frame.paused || count == frame.target ||
                count < frame.manual_min || count > frame.manual_max) throw new ArgumentException("Invalid population target.");
            return string.Format(CultureInfo.InvariantCulture, "admit {0} --started {1} --expected {2}",
                count, frame.started, frame.target);
        }
        public void Admit(Snapshot frame, int count, Action<bool> sent)
        {
            Submit(AdmitArguments(frame, count), sent);
        }
        void Submit(string arguments, Action<bool> sent)
        {
            if (closed || command != null) throw new InvalidOperationException("Control unavailable.");
            var current = Launch(arguments);
            try { current.BeginOutputReadLine(); }
            catch { Close(current); throw; }
            command = current;
            Task.Run(delegate {
                bool success = false;
                // Let the manager's six-second deadline finish first.
                try { success = current.WaitForExit(9000) && current.ExitCode == 0; }
                catch (Exception) { }
                if (!closed && !ui.HasShutdownStarted) {
                    ui.BeginInvoke(new Action(delegate {
                        if (closed) return;
                        Close(current); command = null;
                        sent(success);
                    }));
                }
            });
        }
        static void Close(Process process)
        {
            if (process == null) return;
            try { if (!process.HasExited) process.Kill(); } catch (Exception) { }
            process.Dispose();
        }
        public void Dispose()
        {
            if (closed) return;
            closed = true;
            stop.Cancel();
            Close(monitor); Close(command);
            stop.Dispose();
        }
    }

    internal static class Paint
    {
        public static SolidColorBrush Ink(byte alpha, byte r, byte g, byte b)
        {
            var brush = new SolidColorBrush(Color.FromArgb(alpha, r, g, b));
            brush.Freeze();
            return brush;
        }
        public static RadialGradientBrush Light(byte alpha, byte r, byte g, byte b)
        {
            var glow = new RadialGradientBrush(Color.FromArgb(alpha, r, g, b), Color.FromArgb(0, r, g, b));
            glow.Freeze();
            return glow;
        }
        public static Pen Stroke(Brush brush, double width)
        {
            var pen = new Pen(brush, width);
            pen.Freeze();
            return pen;
        }
        static readonly Typeface Face = new Typeface(new FontFamily("Segoe UI"), FontStyles.Normal, FontWeights.SemiBold, FontStretches.Normal);
        public static FormattedText Label(Visual view, string text, double size, Brush brush)
        {
            return new FormattedText(text, CultureInfo.CurrentUICulture, FlowDirection.LeftToRight,
                Face, size, brush, VisualTreeHelper.GetDpi(view).PixelsPerDip);
        }
        public static readonly Brush Ice = Ink(255, 214, 241, 255);
        public static readonly Brush Muted = Ink(255, 142, 170, 197);
        public static readonly Brush Aqua = Ink(255, 95, 241, 216);
        public static readonly Brush Gold = Ink(255, 255, 196, 112);
        public static readonly Pen Hairline = Stroke(Ink(42, 159, 211, 240), 0.8);
    }

    // An inert decorative sky, drawn on resize only. It is a separate visual
    // from the projected systems and is never consulted for hit testing.
    public sealed class Sky : FrameworkElement
    {
        protected override void OnRender(DrawingContext dc)
        {
            double w = ActualWidth, h = ActualHeight;
            dc.DrawRectangle(new LinearGradientBrush(Color.FromRgb(12, 26, 42), Color.FromRgb(7, 15, 29), 15), null, new Rect(RenderSize));
            dc.DrawEllipse(Paint.Light(85, 31, 94, 137), null, new Point(w * .76, h * .35), w * .55, h * .95);
            dc.DrawEllipse(Paint.Light(45, 81, 59, 145), null, new Point(w * .42, h), w * .34, h * .8);
            var random = new Random(1931);
            var cloud = Paint.Light(8, 86, 142, 190);
            for (int i = 0; i < 145; ++i) {
                double x = random.NextDouble();
                double y = 1.48 - x * 1.42 + .17 * Math.Sin(x * 9) + (random.NextDouble() - .5) * .48;
                dc.DrawEllipse(cloud, null, new Point(w * x, h * y), 13 + random.NextDouble() * 70, 9 + random.NextDouble() * 43);
            }
            Brush[] stars = { Paint.Ink(60, 177, 208, 237), Paint.Ink(89, 174, 210, 246), Paint.Ink(150, 222, 237, 255) };
            for (int i = 0; i < 1850; ++i) {
                double x = random.NextDouble(), y = random.NextDouble();
                if (i < 750) y = 1.48 - x * 1.42 + .17 * Math.Sin(x * 9) + (y - .5) * .58;
                double radius = .20 + .56 * Math.Pow(random.NextDouble(), 3);
                dc.DrawEllipse(stars[i % 3], null, new Point(w * x, h * y), radius, radius);
            }
            var shade = new LinearGradientBrush(Color.FromArgb(255, 11, 25, 41), Color.FromArgb(0, 11, 25, 41), 0);
            shade.GradientStops.Add(new GradientStop(Color.FromArgb(229, 11, 25, 41), .20));
            shade.GradientStops.Add(new GradientStop(Color.FromArgb(0, 11, 25, 41), .47));
            dc.DrawRectangle(shade, null, new Rect(RenderSize));
        }
    }

    // A uniform-scale, north-up projection of occupied systems, in light years.
    // No inferred gates, routes or positions. Only positive system IDs are plotted.
    public sealed class Atlas : FrameworkElement
    {
        static readonly Pen Guide = Paint.Stroke(Paint.Ink(30, 152, 215, 254), .8);
        static readonly Pen Ring = Paint.Stroke(Paint.Ink(88, 142, 213, 246), 1);
        static readonly Pen Selected = Paint.Stroke(Paint.Ice, 1.1);
        static readonly Pen Tracking = Paint.Stroke(Paint.Aqua, 1.7);
        static readonly Brush AquaGlow = Paint.Light(102, 26, 233, 211);
        static readonly Brush GoldGlow = Paint.Light(100, 255, 153, 61);
        static readonly Brush Plate = Paint.Ink(229, 7, 18, 32);
        readonly List<Location> points = new List<Location>();
        readonly Dictionary<long, Point> projected = new Dictionary<long, Point>();
        readonly Dictionary<long, Rect> labels = new Dictionary<long, Rect>();
        Dictionary<long, Location> systems;
        Pen fillRing;
        Rect bounds = Rect.Empty;
        Vector pan;
        double zoom = 1, followScale = 1, markerScale = 1;
        Point origin;
        Vector previous;
        long focus, hover, followedSystem;
        bool idle = true, following;
        public event Action<long> Picked;
        public event Action Panned;
        public int OccupiedCount { get { return points.Count; } }
        // Activity, wallet and history updates often leave the entire map
        // unchanged. Keep its drawing and hit targets until something moves.
        bool SameMap(Snapshot frame)
        {
            if (idle || frame == null || fillRing != frame.FillRing || points.Count != frame.Places.Count) return false;
            foreach (Location point in points) {
                Location next;
                if (!frame.Places.TryGetValue(point.Id, out next) || point.Count != next.Count ||
                    point.Flying != next.Flying || point.NewFills != next.NewFills ||
                    point.Position != next.Position || point.Name != next.Name) return false;
            }
            return true;
        }
        public void Update(Snapshot frame)
        {
            if (SameMap(frame)) return;
            points.Clear(); bounds = Rect.Empty;
            idle = frame == null;
            systems = idle ? null : frame.Places;
            fillRing = idle ? null : frame.FillRing;
            if (frame != null) {
                points.AddRange(frame.Places.Values);
                foreach (Location p in points) bounds.Union(p.Position);
                points.Sort(delegate(Location a, Location b) {
                    int order = b.Count.CompareTo(a.Count);
                    return order == 0 ? a.Id.CompareTo(b.Id) : order;
                });
            }
            // The selection is resolved after the roster filter is applied.
            if (idle) focus = hover = 0;
            InvalidateVisual();
        }
        public void FocusSystem(long id) { if (focus != id) { focus = id; InvalidateVisual(); } }
        public void FollowSystem(bool enabled, long systemId)
        {
            if (following == enabled && followedSystem == systemId) return;
            // A manual pan releases the lock without jumping to a different scale.
            if (following && !enabled) zoom *= followScale;
            following = enabled;
            followedSystem = enabled ? systemId : 0;
            hover = 0;
            Cursor = Cursors.Arrow;
            if (enabled && followedSystem == 0) Fit();
            else InvalidateVisual();
        }
        public void Fit() { zoom = 1; followScale = 1; pan = new Vector(); InvalidateVisual(); }
        double Radius(Location point)
        {
            return Math.Max(1.4, markerScale * (3.2 + Math.Min(7, Math.Log(point.Count) * 1.6)));
        }
        long Hit(Point mouse)
        {
            double nearest = 14 * 14;
            long result = 0;
            foreach (var item in projected) {
                double dist = (item.Value - mouse).LengthSquared;
                if (dist < nearest) { result = item.Key; nearest = dist; }
            }
            if (result == 0) {
                foreach (var label in labels) if (label.Value.Contains(mouse)) return label.Key;
            }
            return result;
        }
        protected override void OnMouseMove(MouseEventArgs args)
        {
            Point mouse = args.GetPosition(this);
            if (IsMouseCaptured) {
                Vector delta = mouse - origin;
                if (delta.LengthSquared < 16) return;
                if (following && Panned != null) Panned();
                pan = previous + delta; InvalidateVisual(); return;
            }
            long id = Hit(mouse);
            if (id == hover) return;
            hover = id;
            Cursor = id == 0 ? Cursors.Arrow : Cursors.Hand;
            InvalidateVisual();
        }
        protected override void OnMouseLeave(MouseEventArgs args)
        {
            if (hover != 0) { hover = 0; Cursor = Cursors.Arrow; InvalidateVisual(); }
        }
        protected override void OnMouseLeftButtonDown(MouseButtonEventArgs args)
        {
            origin = args.GetPosition(this); previous = pan; CaptureMouse(); args.Handled = true;
        }
        protected override void OnMouseLeftButtonUp(MouseButtonEventArgs args)
        {
            if (!IsMouseCaptured) return;
            ReleaseMouseCapture();
            Point mouse = args.GetPosition(this);
            if ((mouse - origin).Length < 4 && Picked != null) {
                pan = previous;
                Picked(Hit(mouse));
            }
            args.Handled = true;
        }
        protected override void OnMouseWheel(MouseWheelEventArgs args)
        {
            double next = Math.Min(48, Math.Max(1, zoom * (args.Delta > 0 ? 1.32 : 1 / 1.32)));
            Vector cursor = args.GetPosition(this) - new Point(ActualWidth * .5, ActualHeight * .5);
            pan = next == 1 ? new Vector() : cursor - (cursor - pan) * (next / zoom);
            zoom = next; InvalidateVisual(); args.Handled = true;
        }
        static Point Polar(Point center, double radius, double angle)
        {
            return new Point(center.X + Math.Cos(angle) * radius, center.Y + Math.Sin(angle) * radius);
        }
        void DrawScope(DrawingContext dc, Point center, double radius)
        {
            for (int i = 1; i <= 4; ++i) dc.DrawEllipse(null, Guide, center, i * radius / 3, i * radius / 3);
            for (int i = 0; i < 72; ++i) {
                double angle = i * Math.PI / 36;
                dc.DrawLine(i % 6 == 0 ? Ring : Paint.Hairline, Polar(center, radius, angle),
                    Polar(center, radius + (i % 6 == 0 ? 6 : 2.5), angle));
            }
            dc.DrawLine(Guide, new Point(idle ? center.X - radius : 10, center.Y), new Point(ActualWidth - 10, center.Y));
            dc.DrawLine(Guide, new Point(center.X, 12), new Point(center.X, ActualHeight - 12));
        }
        // In the absence of a run, a fixed illustration replaces the map.
        // It has no hit targets, status colours or data labels.
        static void DrawOrbit(DrawingContext dc, Point center, double radius)
        {
            dc.DrawEllipse(Paint.Light(150, 71, 158, 214), null, center, radius * 2.08, radius * 2.08);
            dc.PushTransform(new RotateTransform(-27, center.X, center.Y));
            var orbit = Paint.Stroke(Paint.Ink(148, 130, 220, 254), 1.1);
            dc.DrawEllipse(null, orbit, center, radius * 1.93, radius * .44);
            dc.DrawEllipse(null, Ring, center, radius * 1.73, radius * .39);
            var surface = new RadialGradientBrush {
                Center = new Point(.34, .63), GradientOrigin = new Point(.34, .63), RadiusX = .74, RadiusY = .74
            };
            surface.GradientStops.Add(new GradientStop(Color.FromRgb(6, 15, 28), .1));
            surface.GradientStops.Add(new GradientStop(Color.FromRgb(19, 37, 57), .74));
            surface.GradientStops.Add(new GradientStop(Color.FromRgb(37, 90, 125), .90));
            surface.GradientStops.Add(new GradientStop(Color.FromRgb(119, 223, 255), .966));
            surface.GradientStops.Add(new GradientStop(Color.FromRgb(240, 251, 255), 1));
            dc.DrawEllipse(surface, Ring, center, radius, radius);
            dc.PushClip(new RectangleGeometry(new Rect(center.X - radius * 2, center.Y, radius * 4, radius)));
            dc.DrawEllipse(null, orbit, center, radius * 1.93, radius * .44);
            dc.DrawEllipse(null, Ring, center, radius * 1.73, radius * .39);
            dc.Pop();
            dc.Pop();
            Point flare = Polar(center, radius, -.97);
            dc.DrawEllipse(Paint.Light(130, 173, 236, 255), null, flare, radius * .72, radius * .72);
            dc.DrawEllipse(Paint.Light(208, 233, 251, 255), null, flare, radius * 1.15, 1.4);
        }
        protected override void OnRender(DrawingContext dc)
        {
            double w = ActualWidth, h = ActualHeight;
            projected.Clear(); labels.Clear();
            if (w < 146 || h < 100) return;
            dc.DrawRectangle(Brushes.Transparent, null, new Rect(RenderSize));
            Point center = new Point(w * (idle ? .60 : .5), h * .5);
            DrawScope(dc, center, Math.Min(w, h) * .41);
            if (idle) { DrawOrbit(dc, center, Math.Min(w, h) * .232); return; }
            if (bounds.IsEmpty) return;
            double fitX = bounds.Width == 0 ? double.MaxValue : (w - 145) / bounds.Width;
            double fitY = bounds.Height == 0 ? double.MaxValue : (h - 96) / bounds.Height;
            bool singlePosition = bounds.Width == 0 && bounds.Height == 0;
            double scale = singlePosition ? 1 : Math.Min(fitX, fitY) * zoom;
            var mid = new Point(bounds.X + bounds.Width * .5, bounds.Y + bounds.Height * .5);
            // Recompute after every resize, zoom or changed extent. A location
            // change is a new observation, not a synthetic journey between points.
            Location anchor;
            followScale = 1;
            if (following && systems.TryGetValue(followedSystem, out anchor)) {
                // At normal zoom keep the other occupied systems in view, even
                // when the tracked pilot is on the edge of the active region.
                if (!singlePosition) {
                    var offset = anchor.Position - mid;
                    double spanX = bounds.Width + 2 * Math.Abs(offset.X);
                    double spanY = bounds.Height + 2 * Math.Abs(offset.Y);
                    double fit = Math.Min(spanX == 0 ? double.MaxValue : (w - 145) / spanX,
                        spanY == 0 ? double.MaxValue : (h - 96) / spanY);
                    followScale = fit / Math.Min(fitX, fitY);
                    scale = fit * zoom;
                }
                pan = new Vector((mid.X - anchor.Position.X) * scale, (anchor.Position.Y - mid.Y) * scale);
            }
            // Reduce overlapping halos as occupied systems crowd the map.
            // Zooming in restores their scale without changing any positions.
            double width = Math.Max(32, bounds.Width * scale);
            double height = Math.Max(32, bounds.Height * scale);
            markerScale = Math.Min(1, Math.Max(.22, Math.Sqrt(width * height / points.Count) / 30));
            // Keep the legend, watch chip and market annotation clear on zoom.
            dc.PushClip(new RectangleGeometry(new Rect(0, 18, w, h - 50)));
            Location active = null, hovered = null;
            for (int i = points.Count - 1; i >= 0; --i) {
                Location place = points[i];
                Vector v = place.Position - mid;
                Point at = center + pan + new Vector(v.X * scale, -v.Y * scale);
                if (at.X < 0 || at.Y < 18 || at.X > w || at.Y > h - 32) continue;
                projected[place.Id] = at;
                bool flight = place.Flying > 0;
                double r = Radius(place);
                if (r >= 2) {
                    double glow = r * (1.9 + markerScale * 1.4);
                    dc.DrawEllipse(flight ? AquaGlow : GoldGlow, null, at, glow, glow);
                }
                dc.DrawEllipse(flight ? Paint.Aqua : Paint.Gold, null, at, r, r);
                if (r >= 2) dc.DrawEllipse(Paint.Ice, null, at, r * .43, r * .43);
                if (place.NewFills > 0 && fillRing != null) dc.DrawEllipse(null, fillRing, at, r + 12, r + 12);
                if (place.Id == (following ? followedSystem : focus)) active = place;
                if (place.Id == hover) hovered = place;
            }
            var occupied = new List<Rect>();
            if (hovered != null) Label(dc, hovered, true, occupied);
            if (active != null && active != hovered) Label(dc, active, true, occupied);
            int attempted = 0;
            foreach (Location place in points) {
                if (occupied.Count >= 9 || attempted >= 60) break;
                if (place == active || place == hovered || !projected.ContainsKey(place.Id)) continue;
                attempted++;
                Label(dc, place, false, occupied);
            }
            dc.Pop();
            if (!singlePosition && scale > 0 && !double.IsInfinity(scale)) {
                double step = Math.Pow(10, Math.Floor(Math.Log10(70 / scale)));
                if (step * scale < 14) step *= 5; else if (step * scale < 35) step *= 2;
                double stop = 12 + step * scale;
                dc.DrawLine(Ring, new Point(12, h - 14), new Point(stop, h - 14));
                dc.DrawLine(Ring, new Point(12, h - 17), new Point(12, h - 11));
                dc.DrawLine(Ring, new Point(stop, h - 17), new Point(stop, h - 11));
                dc.DrawText(Paint.Label(this, step.ToString("G3", CultureInfo.InvariantCulture) + " ly", 11, Paint.Muted), new Point(stop + 6, h - 22));
            }
        }
        void Label(DrawingContext dc, Location place, bool emphasized, List<Rect> occupied)
        {
            Point at = projected[place.Id];
            bool tracked = following && place.Id == followedSystem;
            if (emphasized) {
                double radius = Radius(place) + 5;
                dc.DrawEllipse(null, Selected, at, radius, radius);
                dc.DrawEllipse(null, Ring, at, radius + 4, radius + 4);
                if (tracked) {
                    for (int i = 0; i < 4; ++i) {
                        double angle = i * Math.PI / 2;
                        dc.DrawLine(Tracking, Polar(at, radius + 1, angle), Polar(at, radius + 10, angle));
                    }
                }
            }
            string words = place.Name + (place.Count > 1 || emphasized ? "  \u00b7  " + Snapshot.Money(place.Count) : "");
            bool details = place.Id == hover;
            if (details) words += "\n" + Snapshot.Money(place.Flying) + " in space, " + Snapshot.Money(place.Count - place.Flying) + " docked";
            bool traded = details && place.NewFills > 0;
            if (traded) words += "\nPilot fills +" + Snapshot.Money(place.NewFills) + " \u00b7 May be remote";
            FormattedText text = Paint.Label(this, words, emphasized ? 13 : 12, Paint.Ice);
            text.MaxTextWidth = Math.Min(details ? 224 : 145, ActualWidth - 16);
            text.MaxLineCount = traded ? 3 : details ? 2 : 1; text.Trimming = TextTrimming.CharacterEllipsis;
            double width = text.Width + 12, height = text.Height + 6;
            double gap = Math.Max(10, Radius(place) + (tracked ? 19 : place.NewFills > 0 && fillRing != null ? 15 : emphasized ? 11 : 3));
            // Try both sides and both poles before covering a neighbouring
            // marker. Only a selected or hovered label gets a fallback.
            double y = Math.Max(18, Math.Min(ActualHeight - 32 - height, at.Y - height / 2));
            double x = Math.Max(0, Math.Min(ActualWidth - width, at.X - width / 2));
            var box = Rect.Empty;
            var fallback = Rect.Empty;
            foreach (Rect candidate in new[] {
                new Rect(at.X + gap, y, width, height), new Rect(at.X - gap - width, y, width, height),
                new Rect(x, at.Y - gap - height, width, height), new Rect(x, at.Y + gap, width, height) }) {
                if (candidate.Left < 0 || candidate.Right > ActualWidth || candidate.Top < 18 ||
                    candidate.Bottom > ActualHeight - 32 || occupied.Exists(other => other.IntersectsWith(candidate))) continue;
                if (fallback.IsEmpty) fallback = candidate;
                var safe = candidate;
                safe.Inflate(6, 6);
                bool clear = true;
                foreach (var item in projected) {
                    if (item.Key != place.Id && safe.Contains(item.Value)) { clear = false; break; }
                }
                if (clear) { box = candidate; break; }
            }
            if (box.IsEmpty && emphasized) box = fallback;
            if (box.IsEmpty) return;
            dc.DrawRoundedRectangle(Plate, emphasized ? Ring : null, box, 5, 5);
            dc.DrawText(text, new Point(box.X + 6, box.Y + 3));
            labels[place.Id] = box;
            occupied.Add(box);
        }
    }

    // The manager supplies the actual sample times. A refresh of the console
    // must never count as another reading or smooth over a stall.
    public sealed class LoadChart : FrameworkElement
    {
        const int Time = 0, Online = 1, Active = 2, Systems = 3, Cpu = 4, Server = 5, Queue = 6,
                  Memory = 7, Calls = 8, Paused = 9, Disk = 10, BotRam = 11, GameRam = 12,
                  FlightPrimary = 13, FlightSecondary = 14;
        static readonly Pen PrimaryLine = Line(Paint.Aqua, 1.8);
        static readonly Pen SecondaryLine = Line(Paint.Ink(255, 190, 177, 255), 1.7);
        static readonly Pen Limit = Line(Paint.Ink(132, 251, 184, 124), 1, true);
        static readonly Brush Tint = Paint.Ink(17, 95, 241, 216);
        static readonly Pen CursorLine = Paint.Stroke(Paint.Ice, 1);
        static readonly Brush Hold = Paint.Ink(53, 255, 180, 100);
        readonly List<long?[]> samples = new List<long?[]>(60);
        // A second instance draws server frames. It keeps only the 60
        // intervals and resolved system names, never a whole pilot roster.
        List<TickFrame> intervals;
        Dictionary<long, string> systemNames;
        long run;
        string mode, volume;
        bool connected, pauses;
        int period;
        const int StartTime = 13, Observations = 14;
        int inspected = -1;
        double left, right;
        public int Count { get { return intervals != null ? intervals.Count : samples.Count; } }
        public int DiskReadings { get; private set; }
        public bool HasGaps { get; private set; }
        public string Primary { get; private set; }
        public string Secondary { get; private set; }
        public event Action Changed;

        static Pen Line(Brush color, double thickness, bool dashed = false)
        {
            var pen = new Pen(color, thickness) { LineJoin = PenLineJoin.Round };
            if (dashed) pen.DashStyle = DashStyles.Dash;
            pen.Freeze();
            return pen;
        }

        public LoadChart()
        {
            Focusable = true;
            Cursor = Cursors.Cross;
            System.Windows.Controls.ToolTipService.SetInitialShowDelay(this, 350);
            System.Windows.Controls.ToolTipService.SetShowDuration(this, 30000);
            System.Windows.Automation.AutomationProperties.SetHelpText(this,
                "Use Left and Right to inspect samples. Home selects the first, End returns to the latest. Amber marks group pauses or recalls.");
        }
        protected override System.Windows.Automation.Peers.AutomationPeer OnCreateAutomationPeer()
        {
            return new System.Windows.Automation.Peers.FrameworkElementAutomationPeer(this);
        }
        long At(int index) { return intervals != null ? intervals[index].end_ms : samples[index][Time].Value; }
        string Stamp(int index) { return intervals != null ? intervals[index].Clock : Snapshot.Clock(At(index)); }
        long Beginning(int index) { return period == 0 ? At(index) : samples[index][StartTime].Value; }
        bool Gap(int index)
        {
            if (index == 0) return false;
            if (intervals == null) return Beginning(index) - At(index - 1) > 10;
            return intervals[index].sequence != intervals[index - 1].sequence + 1 ||
                At(index) - At(index - 1) > 10000 || intervals[index].Irregular;
        }
        long? PointValue(int index, int field)
        {
            if (intervals == null) return Read(samples[index], field);
            long? value = intervals[index].Reading(mode, field == FlightPrimary);
            return value >= 0 ? value : null;
        }
        bool Mark(int index)
        {
            return intervals != null ? intervals[index].missed > 0 : Read(samples[index], Paused) == 1;
        }
        static long? Read(long?[] sample, int field)
        {
            if (field >= sample.Length || sample[field] < 0) return null;
            // The disk counter is optional. 101 means unavailable, while zero
            // is a measured idle volume. Earlier managers supplied ten fields.
            if ((field == Cpu || field == Disk) && sample[field] > 100) return null;
            if ((field == BotRam || field == GameRam) && sample[field] == 0) return null;
            if (field == Server && !(Read(sample, Calls) > 0)) return null;
            if ((field == Server || field == Queue) && sample[field] == 0) return null;
            return sample[field];
        }
        static string Value(long?[] sample, int field, string suffix = "")
        {
            long? value = Read(sample, field);
            return value.HasValue ? Snapshot.Money(value.Value) + suffix : "\u2014";
        }
        bool Same(long?[][] rows)
        {
            if (rows.Length != Count) return false;
            for (int i = 0; i < Count; i++) {
                if (rows[i] == null || rows[i].Length != samples[i].Length) return false;
                for (int j = 0; j < rows[i].Length; j++)
                    if (rows[i][j] != samples[i][j]) return false;
            }
            return true;
        }
        public void Observe(long?[][] rows, string view, bool live, string letter)
        {
            ObserveRange(rows, view, live, letter, 0);
        }
        public void ObserveRange(long?[][] rows, string view, bool live, string letter, int seconds)
        {
            if (seconds != 60 && seconds != 720) seconds = 0;
            if (seconds != period || !Same(rows)) {
                long selected = inspected >= 0 && period == seconds ? Beginning(inspected) : 0;
                period = seconds;
                samples.Clear();
                inspected = -1;
                DiskReadings = 0;
                HasGaps = pauses = false;
                for (int i = Math.Max(0, rows.Length - 60); i < rows.Length; i++) {
                    var row = rows[i];
                    if (row == null || row.Length < 2 || !(row[Time] > 0)
                        || row[Time] > 253402300799L || Count > 0 && row[Time] <= At(Count - 1)) continue;
                    if (period == 0) {
                        if (row.Length > Disk + 1 && row.Length != GameRam + 1) continue;
                    } else if (row.Length != Observations + 1 || !(row[StartTime] > 0) || !(row[Observations] > 0)
                        || row[Time] < row[StartTime] || row[Time] - row[StartTime] >= period
                        || row[Observations] > period || Count > 0 && row[StartTime] <= At(Count - 1)) continue;
                    if (row[period == 0 ? Time : StartTime] == selected) inspected = Count;
                    samples.Add(row);
                    if (Read(row, Disk).HasValue) DiskReadings++;
                    HasGaps |= Gap(Count - 1);
                    pauses |= Read(row, Paused) == 1;
                }
            } else if (view == mode && connected == live && volume == letter) return;
            volume = letter;
            mode = view;
            connected = live;
            RefreshReading();
        }
        public void ObserveSimulation(Snapshot frame, string view, bool live)
        {
            if (intervals == null) {
                intervals = new List<TickFrame>(60);
                systemNames = new Dictionary<long,string>();
                System.Windows.Controls.ToolTipService.SetShowsToolTipOnKeyboardFocus(this, true);
                System.Windows.Automation.AutomationProperties.SetHelpText(this,
                    "Use Left and Right to inspect intervals. Home selects the first, End returns to the latest. Amber marks missed deadlines.");
            }
            TickFrame last = frame.simulation != null && frame.simulation.Available ? frame.simulation.latest : null;
            var history = frame.tick_history;
            // A completed interval is immutable. Roster-only updates and
            // repeated polls must never introduce another point or redraw.
            bool same = run == frame.started && (last == null ? Count == 0 :
                Count > 0 && intervals[Count - 1].sequence == last.sequence && At(Count - 1) == last.end_ms &&
                (history == null ? Count == 1 : history.Length == Count && history[0] != null && history[0].end_ms == At(0)));
            if (same && mode == view && connected == live) return;
            if (!same) {
                long selected = inspected >= 0 && run == frame.started ? At(inspected) : 0;
                run = frame.started;
                inspected = -1;
                HasGaps = pauses = false;
                intervals.Clear();
                systemNames.Clear();
                if (last != null) {
                    if (history != null) {
                        for (int i = Math.Max(0, history.Length - 60); i < history.Length; ++i) {
                            var item = history[i];
                            if (item == null || !item.Usable || item.sequence >= last.sequence || item.end_ms >= last.end_ms) continue;
                            if (Count > 0 && (item.sequence <= intervals[Count - 1].sequence || item.end_ms <= At(Count - 1))) continue;
                            intervals.Add(item);
                        }
                    }
                    if (Count == 60) intervals.RemoveAt(0);
                    intervals.Add(last);
                    for (int i = 0; i < Count; ++i) {
                        if (At(i) == selected) inspected = i;
                        HasGaps |= Gap(i);
                        pauses |= Mark(i);
                        long id = intervals[i].worst_system ?? 0;
                        if (id <= 0 || systemNames.ContainsKey(id)) continue;
                        string name = frame.SystemName(id);
                        systemNames[id] = String.IsNullOrEmpty(name) ? "System " + id : name;
                    }
                }
            }
            mode = view;
            connected = live;
            RefreshReading();
        }
        void RefreshReading()
        {
            int index = inspected < 0 ? Count - 1 : inspected;
            string detail = "Waiting for the first host sample";
            Primary = Secondary = "";
            if (intervals != null) {
                detail = "Server timing unavailable";
                if (index >= 0) {
                    var row = intervals[index];
                    string unit = mode == "Activity" ? "" : " ms";
                    Primary = (mode == "Activity" ? "Mining cycles " : mode == "Phases" ? "Wake " : "p99 ")
                        + FlightStats.Number(PointValue(index, FlightPrimary), unit);
                    Secondary = (mode == "Activity" ? "Combat hits " : mode == "Phases" ? "Work " : "Max ")
                        + FlightStats.Number(PointValue(index, FlightSecondary), unit);
                    string name;
                    systemNames.TryGetValue(row.worst_system ?? 0, out name);
                    string heading = mode == "Activity" ? "Counts in this interval    " + Primary + "    " + Secondary + "\n" : "";
                    if (mode == "Writes") {
                        Primary = "DB " + TickFrame.RateLabel(row.Reading(mode, true));
                        Secondary = "WAL " + TickFrame.RateLabel(row.Reading(mode, false));
                        heading = row.WriteDetail + "\n\n";
                    }
                    detail = heading + row.Detail(name) + (Gap(index) ? "\nGap or irregular interval at this reading" : "");
                }
            } else if (index >= 0) {
                var row = samples[index];
                if (mode == "Latency") {
                    Primary = "Server " + Value(row, Server, " ms");
                    Secondary = "Queue " + Value(row, Queue, " ms");
                } else if (mode == "Pilots") {
                    Primary = "Online " + Value(row, Online);
                    Secondary = "Active " + Value(row, Active);
                } else if (mode == "Ram") {
                    Primary = "Bots " + Value(row, BotRam, " MiB");
                    Secondary = "Server " + Value(row, GameRam, " MiB");
                } else if (mode == "Disk") {
                    Primary = (String.IsNullOrEmpty(volume) ? "Disk" : volume) + "  " + Value(row, Disk, "% busy");
                    Secondary = Read(row, Disk).HasValue ? "All apps" : "Unavailable";
                } else {
                    Primary = "CPU " + Value(row, Cpu, "%");
                    Secondary = Value(row, Memory, " MiB free");
                }
                string prefix = period == 0 ? "" : Snapshot.Clock(Beginning(index)) + " \u2013 ";
                string peak = period == 0 ? "" : "Peak ";
                if (period != 0 && mode != "Pilots" && mode != "Ram") Primary = peak + Primary;
                detail = prefix + Snapshot.Clock(At(index)) + (Read(row, Paused) == 1 ? "   Group paused or recalled" : "")
                    + (period == 0 ? "" : "    " + Value(row, Observations) + " readings\nPopulation and memory at the end of this interval")
                    + "\n" + Value(row, Online) + " online   " + Value(row, Active) + " active   " + Value(row, Systems) + " systems"
                    + "\n" + peak + "Host CPU " + Value(row, Cpu, "%") + "   " + Value(row, Memory, " MiB free")
                    + (mode == "Ram" || row.Length > BotRam ? "\n" + Resident.Describe(Read(row, BotRam), Read(row, GameRam)) : "")
                    + (period == 0 ? "" : "\nHighest five-second p99 for each series")
                    + "\nServer round-trip p99   " + Value(row, Server, " ms") + "   (" + Value(row, Calls)
                    + (period == 0 ? "" : " total")
                    + (Read(row, Calls) == 1 ? " request)" : " requests)")
                    + "\nLocal station queue p99   " + Value(row, Queue, " ms")
                    + (mode == "Disk" || row.Length > Disk ? "\n" + peak + Snapshot.DiskReading(volume, Read(row, Disk)) : "")
                    + (Gap(index) ? "\nGap before this reading   " + (Beginning(index) - At(index - 1)) + " s" : "")
                    + (Read(row, Server) == null || Read(row, Queue) == null ? "\n\u2014   No samples" : "");
            }
            if (!connected && (intervals == null || Count > 0)) detail = "Last reading\n" + detail;
            ToolTip = detail;
            System.Windows.Automation.AutomationProperties.SetName(this, (mode == "Cpu" ? "CPU" : mode) + " history. " + detail);
            if (Changed != null) Changed();
            InvalidateVisual();
        }
        void Inspect(int index)
        {
            if (index == inspected || index >= Count || index < -1) return;
            inspected = index;
            RefreshReading();
        }
        double X(int index)
        {
            return Count <= 1 ? (left + right) / 2 :
                left + (right - left) * (At(index) - At(0)) / (At(Count - 1) - At(0));
        }
        protected override void OnMouseMove(MouseEventArgs e)
        {
            if (Count == 0) return;
            double x = e.GetPosition(this).X;
            int i = 0;
            while (i + 1 < Count && x > (X(i) + X(i + 1)) / 2) i++;
            Inspect(i);
        }
        protected override void OnMouseLeftButtonDown(MouseButtonEventArgs e) { Focus(); }
        protected override void OnMouseLeave(MouseEventArgs e) { Inspect(-1); }
        protected override void OnLostKeyboardFocus(KeyboardFocusChangedEventArgs e) { Inspect(-1); InvalidateVisual(); }
        protected override void OnGotKeyboardFocus(KeyboardFocusChangedEventArgs e) { InvalidateVisual(); }
        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (Count == 0) return;
            int current = inspected < 0 ? Count - 1 : inspected;
            if (e.Key == Key.Home) Inspect(0);
            else if (e.Key == Key.Left) Inspect(Math.Max(0, current - 1));
            else if (e.Key == Key.Right) Inspect(current + 1 >= Count - 1 ? -1 : current + 1);
            else if (e.Key == Key.End || (e.Key == Key.Escape && inspected >= 0)) Inspect(-1);
            else return;
            e.Handled = true;
        }
        void DrawSeries(DrawingContext dc, int field, Pen pen, double top, double bottom, double ceiling)
        {
            var curve = new StreamGeometry();
            var area = pen == PrimaryLine ? new StreamGeometry() : null;
            using (var fill = area == null ? null : area.Open())
            using (var path = curve.Open()) {
                for (int i = 0; i < Count; i++) {
                    long? value = PointValue(i, field);
                    if (!value.HasValue) continue;
                    var point = new Point(X(i), bottom - (bottom - top) * value.Value / ceiling);
                    bool start = i == 0 || Gap(i) || !PointValue(i - 1, field).HasValue;
                    bool end = i == Count - 1 || Gap(i + 1) || !PointValue(i + 1, field).HasValue;
                    if (start) path.BeginFigure(point, false, false);
                    else path.LineTo(point, true, false);
                    if (fill != null) {
                        if (start) fill.BeginFigure(new Point(point.X, bottom), true, true);
                        fill.LineTo(point, false, false);
                        if (end) fill.LineTo(new Point(point.X, bottom), false, false);
                    }
                    if (start || end || i == inspected) {
                        double radius = i == inspected ? 3.4 : (i == Count - 1 ? 2.7 : 2);
                        dc.DrawEllipse(pen.Brush, i == inspected ? CursorLine : null, point, radius, radius);
                    }
                }
            }
            if (area != null) {
                area.Freeze();
                dc.DrawGeometry(Tint, null, area);
            }
            curve.Freeze();
            dc.DrawGeometry(null, pen, curve);
        }
        protected override void OnRender(DrawingContext dc)
        {
            double w = ActualWidth, h = ActualHeight;
            if (w < 120 || h < 16 || mode == null) return;
            dc.DrawRoundedRectangle(Brushes.Transparent, IsKeyboardFocused ? CursorLine : null, new Rect(1, 1, w - 2, h - 2), 4, 4);
            int first = intervals != null ? FlightPrimary : mode == "Latency" ? Server : mode == "Pilots" ? Online : mode == "Ram" ? BotRam : mode == "Disk" ? Disk : Cpu;
            int second = intervals != null ? FlightSecondary : mode == "Latency" ? Queue : mode == "Pilots" ? Active : mode == "Ram" ? GameRam : -1;
            double max = -1;
            for (int i = 0; i < Count; ++i) {
                max = Math.Max(max, PointValue(i, first) ?? -1);
                if (second >= 0) max = Math.Max(max, PointValue(i, second) ?? -1);
            }
            double top = 8, bottom = h - 20;
            bool percent = first == Cpu || first == Disk;
            max = max < 0 ? max : percent ? 100 : Math.Max(1, max);
            string unit = percent ? "%" : first == Server || intervals != null && mode != "Activity" ? " ms" : "";
            var peak = Paint.Label(this, mode == "Writes" ? TickFrame.RateLabel((long)max) : Snapshot.Money(max) + unit, 11, Paint.Muted);
            left = Math.Max(32, peak.Width + 9);
            right = w - 5;
            if (Count == 0 || bottom < top + 8) {
                string message = Count > 0 ? Primary + "    " + Secondary :
                    intervals != null ? "Server timing unavailable" : "Waiting for the first host sample";
                var blank = Paint.Label(this, message, 12, Paint.Muted);
                dc.DrawText(blank, new Point((w - blank.Width) / 2, (h - blank.Height) / 2));
                return;
            }
            if (max >= 0) {
                dc.DrawText(peak, new Point(left - peak.Width - 6, top - peak.Height / 2));
                var zero = Paint.Label(this, "0" + unit, 11, Paint.Muted);
                dc.DrawText(zero, new Point(left - zero.Width - 6, bottom - zero.Height / 2));
                int divisions = bottom - top >= 64 ? 4 : 1;
                for (int line = 0; line <= divisions; line++) {
                    double y = top + (bottom - top) * line / divisions;
                    dc.DrawLine(Paint.Hairline, new Point(left, y), new Point(right, y));
                }
                int limit = first == Server ? 150 : first == Cpu ? 70 : mode == "Finish" ? 50 : 0;
                double limitY = bottom - (bottom - top) * limit / max;
                if (limit > 0 && limitY - top >= 15 && bottom - limitY >= 15) {
                    var tick = Paint.Label(this, limit + unit, 11, Paint.Gold);
                    dc.DrawText(tick, new Point(left - tick.Width - 6, limitY - tick.Height / 2));
                    dc.DrawLine(Limit, new Point(left, limitY), new Point(right, limitY));
                }
            }
            for (int i = 0; i < Count; i++) {
                if (!Mark(i)) continue;
                double x = X(i);
                double a = i == 0 || Gap(i) ? x - 2 : (X(i - 1) + x) / 2;
                double b = i == Count - 1 || Gap(i + 1) ? x + 2 : (X(i + 1) + x) / 2;
                dc.DrawRectangle(Hold, null, new Rect(a, top, b - a, bottom - top));
            }
            if (inspected >= 0) dc.DrawLine(CursorLine, new Point(X(inspected), top), new Point(X(inspected), bottom));
            if (max >= 0) {
                DrawSeries(dc, first, PrimaryLine, top, bottom, max);
                if (second >= 0) DrawSeries(dc, second, SecondaryLine, top, bottom, max);
            } else {
                string message = mode == "Writes" ? "Server write counters unavailable" :
                    intervals != null ? (mode == "Activity" ? "Activity unavailable" : "No occupied ticks measured") :
                    first == BotRam ? "No process RAM samples" : first == Disk ? "No disk activity samples" : first == Cpu ? "No CPU samples" : first == Online ? "No pilot counts" :
                    samples.TrueForAll(row => Read(row, Calls) == 0) ? "No requests in these samples" : "No latency samples";
                var note = Paint.Label(this, message, 12, Paint.Ice);
                dc.DrawText(note, new Point((left + right - note.Width) / 2, (top + bottom - note.Height) / 2));
            }
            string mark = intervals != null ? "Missed deadline" : "Group pause or recall";
            string caption = inspected >= 0 ? Stamp(inspected) : pauses ? mark : "";
            if (HasGaps && inspected < 0) caption += (pauses ? "  \u00b7  " : "") + "Gaps";
            if (Count == 1) caption = Stamp(0) + (pauses ? "   " + mark : "");
            else {
                if (caption == "") {
                    if (intervals != null && mode == "Writes") caption = "Server writes per second";
                    else if (intervals != null && mode == "Activity")
                        caption = intervals.TrueForAll(r => r.duration_ms >= 4900 && r.duration_ms <= 5100)
                            ? "Counts per ~5 seconds" : "Counts per interval";
                    else if (intervals != null) caption = Count + " intervals";
                    else if (period != 0) caption = (mode == "Pilots" || mode == "Ram" ? "Last" : "Peaks") +
                        (period == 60 ? " per minute" : " per 12 minutes");
                    else if (first != Disk || DiskReadings == Count) caption = Count + " samples";
                    else if (DiskReadings > 0) caption = DiskReadings + " of " + Count + " readings";
                }
                var a = Paint.Label(this, Stamp(0), 11, Paint.Muted);
                var b = Paint.Label(this, Stamp(Count - 1), 11, Paint.Muted);
                dc.DrawText(a, new Point(left, h - a.Height));
                dc.DrawText(b, new Point(right - b.Width, h - b.Height));
            }
            if (caption != "") {
                var info = Paint.Label(this, caption, 11, inspected >= 0 ? Paint.Ice : pauses || HasGaps ? Paint.Gold : Paint.Muted);
                dc.DrawText(info, new Point((left + right - info.Width) / 2, h - info.Height));
            }
        }
    }

    // Keep five minutes of same-run readings. Break the line across gaps
    // without discarding the actual observations on either side.
    public sealed class Trace : FrameworkElement
    {
        readonly List<Point> samples = new List<Point>();
        long run;
        public int Count { get { return samples.Count; } }
        public long SpanSeconds { get { return Count < 2 ? 0 : (long)(samples[Count - 1].X - samples[0].X); } }
        public double Change { get { return Count < 2 ? 0 : samples[Count - 1].Y - samples[0].Y; } }
        bool GapBefore(int i) { return samples[i].X - samples[i - 1].X > 9; }
        public bool HasGaps
        {
            get {
                for (int i = 1; i < Count; ++i) if (GapBefore(i)) return true;
                return false;
            }
        }
        public void Reset() { samples.Clear(); InvalidateVisual(); }
        public void Observe(Snapshot frame)
        {
            if (!frame.running) { Reset(); return; }
            if (run != frame.started || Count > 0 && frame.time < samples[Count - 1].X) samples.Clear();
            run = frame.started;
            if (Count > 0 && frame.time == samples[Count - 1].X) samples.RemoveAt(Count - 1);
            samples.Add(new Point(frame.time, frame.earned - frame.spent));
            while (SpanSeconds > 300) samples.RemoveAt(0);
            InvalidateVisual();
        }
        protected override void OnRender(DrawingContext dc)
        {
            double w = ActualWidth, h = ActualHeight;
            if (w < 20 || h < 18 || Count < 2) return;
            double min = samples[0].Y, max = min;
            foreach (var p in samples) { min = Math.Min(min, p.Y); max = Math.Max(max, p.Y); }
            var area = new StreamGeometry();
            var curve = new StreamGeometry();
            Point last = new Point();
            using (var stroke = curve.Open())
            using (var fill = area.Open()) {
                for (int i = 0; i < Count; ++i) {
                    double x = 6 + (samples[i].X - samples[0].X) / SpanSeconds * (w - 13);
                    double y = max == min ? h / 2 : 6 + (max - samples[i].Y) / (max - min) * (h - 14);
                    last = new Point(x, y);
                    bool start = i == 0 || GapBefore(i);
                    bool end = i == Count - 1 || GapBefore(i + 1);
                    if (start) {
                        stroke.BeginFigure(last, false, false);
                        fill.BeginFigure(new Point(x, h), true, true);
                    } else stroke.LineTo(last, true, false);
                    fill.LineTo(last, true, false);
                    if (end) fill.LineTo(new Point(x, h), true, false);
                    if ((start || end) && i != Count - 1) dc.DrawEllipse(Paint.Aqua, null, last, 2.4, 2.4);
                    if (Count == 2 && start && end && w > 180) {
                        var time = Paint.Label(this, Snapshot.Clock((long)samples[i].X), 11.5, Paint.Muted);
                        dc.DrawText(time, new Point(i == 0 ? x + 9 : x - 9 - time.Width,
                            Math.Max(0, Math.Min(h - time.Height, y - time.Height * .5))));
                    }
                }
            }
            area.Freeze(); curve.Freeze();
            var shade = new LinearGradientBrush(Color.FromArgb(60, 76, 224, 207), Color.FromArgb(0, 76, 224, 207), 90);
            dc.DrawGeometry(shade, null, area);
            dc.DrawGeometry(null, Paint.Stroke(Paint.Aqua, 1.7), curve);
            dc.DrawEllipse(Paint.Light(130, 78, 238, 215), null, last, 7, 7);
            dc.DrawEllipse(Paint.Ice, null, last, 2.4, 2.4);
        }
    }
}
