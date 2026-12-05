// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: 戻した C# がコンパイルできるための名前と型の書き方（D-124 で
// コーパスをビルドし直して見つけたもの）。逆コンパイルした C# をコンパイルし直して動かし、出力がこのプログラムと同じになる
// ことを確かめる。
using System;
using System.Collections.Generic;

// 外側の名前空間の子に、型と同じ名前の名前空間がある（Polly の `Polly.Timeout` と `System.Threading.Timeout`）。
namespace Samples.Timeout
{
    public static class Marker
    {
        public static string Name => "marker";
    }
}

// 外側の名前空間の子に、ほかの名前空間の頭と同じ名前の名前空間がある（Kontent.Statiq の `Kontent.Statiq` と `Statiq.Common`）。
namespace Samples.System
{
    public static class Clock
    {
        public static int Ticks => 3;
    }
}

// 名前空間と同じ名前の型（csharp-pinyin の `Pinyin.Pinyin`）。名前空間の中では、型の方が先に見つかるので修飾しない。
namespace Echo
{
    public sealed class Echo
    {
        private static readonly Lazy<Echo> Shared = new Lazy<Echo>(() => new Echo());
        public static Echo Instance => Shared.Value;
        public string Say(string text) => text + text;
    }
}

// 2 つの名前空間に同じ名前の型（修飾が要る）。
namespace Samples.Threading
{
    public class Timer
    {
        public int Period = 5;
    }
}

namespace Samples.Utils
{
    public static class Waits
    {
        // `Timeout` は名前空間 `Samples.Timeout` に隠されるので、`System.Threading.Timeout` と書く。
        public static long Infinite()
        {
            return global::System.Threading.Timeout.InfiniteTimeSpan.Ticks;
        }

        // `Timer` は 2 つの名前空間にあり、修飾の頭 `System` は名前空間 `Samples.System` に隠される。
        public static string Both()
        {
            using (var timer = new global::System.Threading.Timer(_ => { }, null, global::System.Threading.Timeout.Infinite, global::System.Threading.Timeout.Infinite))
            {
                return (timer != null) + " " + new Samples.Threading.Timer().Period + " " + Samples.System.Clock.Ticks + " " + Samples.Timeout.Marker.Name;
            }
        }
    }
}

namespace Samples
{
    // 本体の無いアクセサーだけのイベント（インターフェイスと abstract）。`{ add; remove; }` と書かない（Quark.Core の CS0073）。
    public interface INotifier
    {
        event EventHandler Changed;
    }

    public abstract class Notifier : INotifier
    {
        public abstract event EventHandler Changed;
    }

    public sealed class Bell : Notifier
    {
        public override event EventHandler Changed;
        public void Ring() => Changed?.Invoke(this, EventArgs.Empty);
    }

    // 基底の呼び出し（`this` と書くと自分に戻って止まらない）。メソッド、プロパティ、インデクサー、イベント、ジェネリック、`new`。
    public class Root
    {
        public virtual int Level { get; set; } = 1;
        public virtual int this[int i] => i;
        public virtual event Action Fired;
        public virtual string Say<T>(T value) => "root " + value;
        public string Plain() => "plain";
        public void Fire() => Fired?.Invoke();
        public override string ToString() => "Root";
    }

    public class Leaf : Root
    {
        public override int Level { get => base.Level + 10; set => base.Level = value * 2; }
        public override int this[int i] => base[i] + 100;
        public override event Action Fired { add { base.Fired += value; } remove { base.Fired -= value; } }
        public override string Say<T>(T value) => base.Say(value) + "!";
        public new string Plain() => base.Plain() + "+";
        public override string ToString() => base.ToString() + ".Leaf";
        public override int GetHashCode() => base.GetHashCode();
        public override bool Equals(object obj) => base.Equals(obj);
        public Func<string> Later() => () => base.ToString();
    }

    // 引数の評価の順（先に積んだ引数を、あとの引数の `new` より先に評価する）と、初期化子の中の `Nullable<T> ?? 値`。
    public sealed class Options
    {
        public static string Log = "";
        public int Size { get; set; }
        public bool Strict { get; set; }
        public DayOfWeek Day { get; set; }
        public Options() { Log += "new "; }
        public static int Next(int n) { Log += n + " "; return n; }
        public static string Join(int a, int b, Options o) => a + b + " " + o.Size + " " + o.Strict + " " + o.Day;
        public static string Make(int? size, bool? strict, DayOfWeek? day)
        {
            Log = "";
            return Join(Next(1), Next(2), new Options { Size = size ?? Next(9), Strict = strict ?? true, Day = day ?? DayOfWeek.Friday }) + " | " + Log;
        }
    }

#if NET
    // record（クラス、派生、位置指定、構造体）。利用者の ToString は残す。
    public abstract record Shape(string Name)
    {
        public int Tag { get; init; }
    }

    public sealed record Box(string Name, int Width) : Shape(Name)
    {
        public string Note { get; init; } = "-";
    }

    public sealed record Dot(string Name) : Shape(Name)
    {
        public override string ToString() => "dot " + Name;
    }

    public readonly record struct Spot(int X, int Y);

    public static class Records
    {
        public static string Show(bool wide, int? tag)
        {
            var box = new Box("b", 3) { Tag = wide ? tag ?? 7 : Options.Next(2), Note = tag.HasValue ? "t" : null };
            var copy = box with { Width = wide ? Options.Next(5) : 6, Note = "n" };
            var spot = new Spot(1, 2);
            var moved = spot with { Y = 9 };
            var (name, width) = copy;
            return box + " " + copy + " " + new Dot("d") + " " + (copy == box) + " " + (copy with { Width = 3, Note = box.Note } == box) + " " + spot + moved + " " + name + width;
        }
    }

    // 構造体の `with`。
    public struct Pair
    {
        public int A { get; init; }
        public int B { get; init; }
        public static Pair Create() => new Pair { A = 1, B = 2 };
        public static string Changed() => Show(Create() with { B = 5 });
        private static string Show(Pair p) => p.A + "," + p.B;
    }
#endif

    // ファイナライザー（`void object.Finalize()` と書かない。CS1519）。
    public class Finalized
    {
        public static int Count;

        ~Finalized()
        {
            Count++;
        }
    }

    public static class Checks
    {
        // 型引数の中に配列のある配列の大きさ（`new KeyValuePair<string, byte[n][]>` と書かない）。
        public static int NestedArrays(int n)
        {
            var pairs = new KeyValuePair<string, byte[]>[n];
            var jagged = new List<int[]>[n][];
            return pairs.Length + jagged.Length;
        }

        // ジェネリックなメソッドの捕まえた変数の型（`!0 copy` と書かない）。
        public static Func<string> Kept<T>(T value) where T : struct
        {
            T? copy = value;
            Func<T, T?> map = v => copy;
            return () => map(value).ToString() + copy;
        }

        // ジェネリックなメソッドに型引数を書いて null を渡す。オーバーロードがあるので、null を引数の型にキャストする（`!!0` と
        // 書かない。Newtonsoft.Json.Tests の `XUnitAssert.AreEqual<Type>((Type)null, …)`）。
        public static string Same<T>(T expected, T actual, string message) => (Equals(expected, actual) ? "same" : "different") + (message ?? "");
        public static string Same(object expected, object actual, string message) => "object";

        public static string Nulls()
        {
            return Same<Type>(null, typeof(int), null) + " " + Same<string>(null, null, "!");
        }

#if NET
        // 定数のスパン（`RuntimeHelpers.CreateSpan`）。配列を受けるほうのオーバーロードへ移らない。
        private static ReadOnlySpan<ulong> Powers => new ulong[] { 1, 10, 18446744073709551615 };
        public static string Pick(ReadOnlySpan<int> values) => "span" + values.Length;
        public static string Pick(int[] values) => "array" + values.Length;

        public static string Spans()
        {
            ReadOnlySpan<char> text = new[] { 'a', '\n' };
            return Pick((ReadOnlySpan<int>)new[] { 1, -2, 3 }) + Pick(new[] { 4 }) + Powers[2] + text.Length;
        }

        // C# 12 のコレクション式をスパンを受ける所へ渡す（コンパイラはインライン配列を作る。`ref` の一時変数のまま書かない。
        // SocialTennis の `Task.WhenAll([a, b])`、CS8172）。
        public static int Sum(ReadOnlySpan<int> values)
        {
            int total = 0;
            foreach (int v in values)
            {
                total += v;
            }
            return total;
        }

        public static int Collected(int a)
        {
            return Sum([a, a + 1, a * 2]) + Sum([Next(a), Next(a + 1)]) + Sum([Next(a), Pair(Next(a), new[] { a }.Length)]);
        }

        private static int Next(int a) => a + 10;
        private static int Pair(int a, int b) => a * b;
#endif

        // 匿名型（コンパイラの作る GetHashCode の中に、あふれる定数の掛け算がある）。
        public static int Anonymous()
        {
            var pair = new { Name = "a", Count = 2 };
            var same = new { Name = "a", Count = 2 };
            return pair.Equals(same) && pair.GetHashCode() == same.GetHashCode() ? 1 : 0;
        }
    }

    public static class Program
    {
        public static int Main()
        {
            Console.WriteLine(Samples.Utils.Waits.Infinite());
            Console.WriteLine(Samples.Utils.Waits.Both());
            Console.WriteLine(Checks.NestedArrays(2) + Checks.Kept(5)() + (new Finalized() != null));
            Console.WriteLine(Checks.Nulls());
            Console.WriteLine(Checks.Anonymous());
#if NET
            Console.WriteLine(Checks.Collected(3));
#endif
            Console.WriteLine(global::Echo.Echo.Instance.Say("e"));
            var bell = new Bell();
            int rings = 0;
            ((INotifier)bell).Changed += (sender, e) => rings++;
            bell.Ring();
            Console.WriteLine(rings);
            Console.WriteLine(Options.Make(null, null, null));
            Console.WriteLine(Options.Make(4, false, DayOfWeek.Monday));
#if NET
            Console.WriteLine(Checks.Spans());
            Console.WriteLine(Pair.Changed());
            Console.WriteLine(Records.Show(true, null) + Records.Show(false, 4));
#endif
            var leaf = new Leaf();
            leaf.Level = 5;
            int fired = 0;
            leaf.Fired += () => fired++;
            leaf.Fire();
            Console.WriteLine(leaf.Level + " " + leaf[3] + " " + fired + " " + leaf.Say(7) + " " + leaf.Plain() + " " + leaf + " " + leaf.Later()());
            Console.WriteLine(leaf.Equals(leaf) && leaf.GetHashCode() == leaf.GetHashCode());
            var list = new List<int> { 1 };
            Console.WriteLine(list.Count);
            return 0;
        }
    }
}
