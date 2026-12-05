// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: 段階 3 の書き方の復元。
// 逆コンパイルした C# をコンパイルし直して動かし、出力がこのプログラムと同じになることを確かめる。
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;

namespace Samples
{
    // System.IO.ErrorEventArgs と名前が重なる型（using System.IO と一緒に使う）。
    public class ErrorEventArgs : EventArgs
    {
        public string Message { get; }

        public ErrorEventArgs(string message)
        {
            Message = message;
        }
    }

    public class Account
    {
        public string Owner { get; set; }

        public decimal Balance { get; private set; }

        public event EventHandler<ErrorEventArgs> Failed;

        public event EventHandler Changed
        {
            add { handlers.Add(value); }
            remove { handlers.Remove(value); }
        }

        private readonly List<EventHandler> handlers = new List<EventHandler>();

        public Account(string owner)
        {
            Owner = owner;
        }

        public void Deposit(decimal amount)
        {
            if (amount <= 0)
            {
                Failed?.Invoke(this, new ErrorEventArgs("bad amount"));
                return;
            }
            Balance += amount;
            foreach (EventHandler handler in handlers)
            {
                handler(this, EventArgs.Empty);
            }
        }
    }

    // ラムダ: 何も捕まえないもの (<>c に入る) と、this を使うもの。
    public class Holder
    {
        private int scale = 5;

        private static int Apply(Func<int, int> f, int value)
        {
            return f(value);
        }

        public string Run()
        {
            int total = Apply(x => x * 3 + 1, 4);
            IEnumerable<int> picked = new List<int> { 3, 1, 2 }.Where(n => n > 1).Select(n => n * scale);
            Action log = () => Console.WriteLine("log");
            log();
            return total + ":" + string.Join(",", picked);
        }
    }

    public sealed class Resource : IDisposable
    {
        public static int Disposed;

        public void Dispose()
        {
            Disposed++;
        }
    }

    // 基底のコンストラクターの引数に、C# のコンパイラが一時変数を使うもの（配列、値型の default）。
    public class Shape<T>
    {
        public string Text { get; }

        public Shape(string[] names, T value, int? count)
        {
            Text = string.Join(",", names) + ":" + value + ":" + (count ?? -1);
        }
    }

    public sealed class Square<T> : Shape<T>
    {
        public Square() : base(new[] { "a", "b" }, default(T), default(int?))
        {
        }
    }

    // 入れ子のオブジェクト初期化子（TUnit の生成コードの形）。
    public class Node
    {
        public string Name { get; set; }
        public Node Parent { get; set; }
        public static Node Keep(string key, Node node) => node;
    }

#if NET
    // required と init のメンバー。.NET 10 の Debug では、初期化子を使い回すローカル変数に作る。
    public class Meta
    {
        public required string Name { get; init; }
        public Meta Parent { get; set; }
    }
#endif

    public static class Program
    {
        private static readonly object Gate = new object();
        private static int counter;

        private static string Describe(int value)
        {
            switch (value)
            {
                case 1:
                    return "one";
                case 2:
                    counter += 10;
                    break;
                case 5:
                case 6:
                    counter++;
                    break;
                default:
                    counter--;
                    break;
            }
            return "n" + counter;
        }

        private static int Total(List<int> values)
        {
            int total = 0;
            foreach (int value in values)
            {
                total += value;
            }
            return total;
        }

        private static string Pick(string first, string fallback, bool flag)
        {
            string chosen = first ?? fallback;
            return flag ? chosen.ToUpper() : chosen;
        }

        // 分かれた道で、out の引数のアドレスを評価スタックに積んだまま進む（ref の一時変数）。
        private static bool Join(object a, object b, out string result)
        {
            result = a?.ToString() + b?.ToString();
            return true;
        }

        private static int Apply(Func<int, int> f, int value)
        {
            return f(value);
        }



        private static int Locked()
        {
            lock (Gate)
            {
                counter <<= 1;
                return counter;
            }
        }

        private static int Used()
        {
            using (Resource resource = new Resource())
            {
                counter ^= 3;
            }
            return Resource.Disposed;
        }

        // 配列を dup したまま ?: を通る連結（分かれ道で配列を持ち回す一時変数。5 つ以上の連結は string.Concat(string[])）。
        static string Greet(string name, bool agree, string color)
        {
            string greeting = "Hello, " + name + (agree ? "!" : "") + " " + color;
            return greeting.Trim();
        }

        // 例外フィルター（catch when）。型と変数のあるもの、変数の無いもの、型の無いもの。
        private static string Filtered(string text, int code)
        {
            try
            {
                return int.Parse(text).ToString();
            }
            catch (FormatException e) when (e.Message.Length > code)
            {
                return "format";
            }
            catch (OverflowException) when (code > 1)
            {
                return "overflow";
            }
            catch when (code < 0)
            {
                return "other";
            }
        }

        // 条件が分かれる例外フィルター（&&、||、?:、否定）。
        private static string Branched(string text, int code)
        {
            try
            {
                if (code == 9)
                {
                    throw new OperationCanceledException();
                }
                if (code == 8)
                {
                    throw new NotSupportedException();
                }
                return int.Parse(text).ToString();
            }
            catch (FormatException e) when (e.Message != null && e.Message.Length > code)
            {
                return "format";
            }
            catch (OverflowException e) when (code > 1 || e.Message.Length == 0)
            {
                return "overflow";
            }
            // int.Parse(null) の ParamName は、.NET では "s"、.NET Framework では "String"。
            catch (ArgumentException e) when (code < 0 ? e.ParamName == "s" || e.ParamName == "String" : !(code == 7 && e.Message.Length > 2))
            {
                return "argument";
            }
            // 値型を返すプロパティを受け手にした呼び出し（`stloc t; ldloca t; call`）と、型のパターンの or。
            catch (OperationCanceledException e) when (e.CancellationToken.Equals(System.Threading.CancellationToken.None) && code > 5)
            {
                return "canceled";
            }
            catch (Exception e) when (e is InvalidOperationException or NotSupportedException)
            {
                return "invalid";
            }
            catch when (code == 3 || code == 4)
            {
                return "other";
            }
        }

        // stackalloc。ポインターに受けるもの（unsafe）と、Span<T> に受けるもの（.NET だけ）。数が変数のもの、定数のもの、?: の片方。
        private static unsafe int Stacked(int n)
        {
            int* squares = stackalloc int[n];
            for (int i = 0; i < n; i++)
            {
                squares[i] = i * i;
            }
            byte* small = stackalloc byte[16];
            small[3] = 7;
            int total = small[3];
            for (int i = 0; i < n; i++)
            {
                total += squares[i];
            }
#if NET
            Span<char> letters = stackalloc char[8];
            letters[0] = (char)('a' + n);
            Span<byte> buffer = n < 64 ? stackalloc byte[n] : new byte[n];
            buffer[n - 1] = 2;
            total += letters[0] + buffer[n - 1];
#endif
            return total;
        }

        private struct Point
        {
            public int X;
            public int Y;
        }

        private static int seed = 4;

        // fixed 文（配列、文字列、フィールドのアドレス、要素のアドレス）と、構造体へのポインターの p->X。
        private static unsafe int Pinned(int[] values, string text, int y)
        {
            int total = 0;
            fixed (int* p = values)
            {
                for (int i = 0; i < values.Length; i++)
                {
                    total += p[i];
                }
                // 違う型のポインターへの代入（IL にはキャストが無い）。
                byte* bytes = (byte*)p;
                total += bytes[4];
            }
            fixed (char* c = text)
            {
                total += c[1];
            }
            fixed (int* s = &seed)
            {
                *s += 1;
                total += *s;
            }
            fixed (int* e = &values[1])
            {
                total += *e * 10;
            }
            Point point = new Point { Y = y };
            Point* q = &point;
            q->X = 3;
            q->Y += q->X;
            total += q->X + (*q).Y;
            return total;
        }

        // 本体から return で抜ける fixed と、try の中の fixed（後片付けが finally になる）。
        private static unsafe int Search(int[] values, int wanted, string text)
        {
            fixed (int* p = values)
            {
                for (int i = 0; i < values.Length; i++)
                {
                    if (p[i] == wanted)
                    {
                        return i;
                    }
                }
            }
            int total = 0;
            try
            {
                fixed (char* c = text)
                {
                    total += c[0];
                }
            }
            finally
            {
                total++;
            }
            return -total;
        }

        private enum Level
        {
            Low = -1,
            Mid = 0,
            High = 1,
        }

        private struct Box
        {
            public int Value;
        }

        // 多次元の配列の初期化子、ほかのアセンブリの列挙型の配列、負の値の列挙型、箱の中のフィールド（unbox; ldfld）、
        // 初期化子つきの stackalloc（ポインターと Span<T>。0 の要素は書き込みが無い）。
        private static unsafe string Initialized(object boxed)
        {
            int[,] grid = new int[3, 2] { { 1, 2 }, { 3, 4 }, { 5, 6 } };
            byte[,,] cube = new byte[2, 2, 2] { { { 1, 2 }, { 3, 4 } }, { { 5, 6 }, { 7, 8 } } };
            DayOfWeek[] days = new DayOfWeek[] { DayOfWeek.Friday, DayOfWeek.Monday, DayOfWeek.Sunday, DayOfWeek.Tuesday };
            Level[] levels = new Level[] { Level.High, Level.Low, Level.Mid, Level.Low };
            int total = grid[2, 1] + cube[1, 0, 1] + (int)days[1] + (int)levels[1] + ((Box)boxed).Value;
            int* p = stackalloc int[4] { 7, 0, 9, total };
            total += p[0] + p[1] + p[2] + p[3];
#if NET
            Span<long> span = stackalloc long[3] { 2L, total, 4L };
            total += (int)(span[0] + span[1] + span[2]);
#endif
            return total + ":" + days.Length + levels.Length;
        }

        private sealed class Marker
        {
            public Point Offset;

            public Point Corner { get; set; }
        }

        private enum Position
        {
            TopLeft,
            BottomRight,
        }

        private static readonly Dictionary<Position, Marker> markers = new Dictionary<Position, Marker>();

        // 受け手の鎖の根だけが null になりうる `?.`（`x?.Offset.X ?? 0`。値型のフィールドとプロパティを通る）。
        private static string Chained(int[] values)
        {
            markers.TryGetValue(Position.TopLeft, out Marker found);
            int left = found?.Offset.X ?? 0;
            int top = markers[Position.BottomRight]?.Corner.Y ?? -1;
            int? length = values?.Length;
            return left + ":" + top + ":" + (length ?? -5) + ":" + (found?.Corner.X ?? 7);
        }

        private struct Line
        {
            public int Width;

            public string Name { get; set; }

            public Point Start;

            public int Twice() => Width * 2;
        }

        private sealed class Border
        {
            public Line? Bottom { get; set; }
        }

        // 受け手が Nullable<T> の `?.`（`line?.Width`。IL は HasValue と GetValueOrDefault）。ラムダの中と、鎖の続き。
        private static string Lifted(Line? line, Border border)
        {
            int? width = line?.Width;
            string name = line?.Name;
            int twice = border.Bottom?.Twice() ?? -1;
            Func<Border, int?> start = b => b.Bottom?.Start.X;
            int length = line?.Name?.Length ?? 0;
            return width + ":" + name + ":" + twice + ":" + start(border) + ":" + length;
        }

        // ほかのアセンブリの拡張メソッドの `?.`（`values?.ToArray() ?? …`、`names?.FirstOrDefault()?.ToUpper()`）。
        private static int Counted(IEnumerable<int> values, List<string> names)
        {
            string first = names?.FirstOrDefault()?.ToUpper();
            Console.Write(first);
            int[] array = values?.ToArray() ?? Array.Empty<int>();
            return array.Length * 10 + array.Length + (first?.Length ?? 0);
        }

        // 拡張メソッドの最初の引数が、メンバーの鎖や拡張メソッドの呼び出しのもの（`map?.Values.AsEnumerable()`、`items?.Cast<object>().ToArray()`）。
        private static int Viewed(Dictionary<string, int> map, System.Collections.IEnumerable items)
        {
            IEnumerable<int> view = map?.Values.AsEnumerable();
            Console.Write(view == null);
            object[] all = items?.Cast<object>().ToArray() ?? Array.Empty<object>();
            return (view?.Sum() ?? -1) + all.Length * 100;
        }

        // C# 14 の `field` を使うプロパティ（自動プロパティと同じ名前のバッキング フィールドを持つが、アクセサーに本体がある）。
        // コンストラクターの代入、初期化子、getter だけのもの、setter で値を直すもの。
        private sealed class Guarded
        {
            private bool disposed;

            public Guarded(string name)
            {
                Name = name;
            }

            public string Name
            {
                get
                {
                    if (disposed)
                    {
                        throw new ObjectDisposedException("Guarded");
                    }
                    return field;
                }
            }

            public int Column => field + 1;

            public int Limit
            {
                get => field;
                set => field = value < 0 ? 0 : value;
            } = 7;

            public string Label => field ?? "none";

            public void Close() => disposed = true;
        }

        private static string FieldBacked()
        {
            Guarded guarded = new Guarded("g");
            string before = guarded.Name + guarded.Column + guarded.Limit + guarded.Label;
            guarded.Limit = -3;
            guarded.Close();
            try
            {
                return before + guarded.Name;
            }
            catch (ObjectDisposedException)
            {
                return before + "|" + guarded.Limit;
            }
        }

        // 引数の中で入れ子になった初期化子。外側の代入の並びの間に、内側の作成が挟まる。
        private static string Nested()
        {
            Node node = Node.Keep("a", new Node { Name = "a", Parent = Node.Keep("b", new Node { Name = "b", Parent = Node.Keep("c", new Node { Name = "c" }) }) });
            return node.Name + node.Parent.Name + node.Parent.Parent.Name;
        }

#if NET
        private static string Required()
        {
            var first = new Meta { Name = "x" };
            var second = new Meta { Name = "y" };
            first.Parent = new Meta { Name = "z" };
            second.Parent = first;
            return second.Name + second.Parent.Name + second.Parent.Parent.Name;
        }
#endif

        public static int Main()
        {
            Console.WriteLine(Nested());
#if NET
            Console.WriteLine(Required());
#endif
            Console.WriteLine(Describe(1) + Describe(2) + Describe(5) + Describe(9));
            Console.WriteLine(Total(new List<int> { 1, 2, 3, 4 }));
            Console.WriteLine(Pick(null, "fb", true) + Pick("a", "b", false));
            Console.WriteLine(new Holder().Run());
            Join(null, 7, out string joined);
            Console.WriteLine(joined);
            Console.WriteLine(Locked());
            Console.WriteLine(Used() + " " + counter);
            Account account = new Account("ann");
            int changed = 0;
            account.Changed += Count;
            account.Failed += Report;
            account.Deposit(5m);
            account.Deposit(-1m);
            account.Owner += "!";
            Console.WriteLine(account.Owner + " " + account.Balance + " " + changed);
            StringBuilder builder = new StringBuilder();
            for (int i = 0; i < 3; i++)
            {
                builder.Append(i).Append(',');
            }
            Console.WriteLine(builder.ToString());
            Console.WriteLine(Path.GetFileName("a/b.txt"));
            Console.WriteLine(Greet("ann", true, "red") + "|" + Greet("bob", false, "blue"));
            Console.WriteLine(Filtered("x", 1) + Filtered("99999999999", 2) + Filtered(null, -1) + Filtered("12", 0));
            Console.WriteLine(Stacked(5) + " " + Stacked(70));
            Console.WriteLine(Branched("x", 1) + Branched("99999999999", 2) + Branched(null, -1) + Branched(null, 5) + Branched("12", 0) + Branched("1", 9) + Branched("1", 8));
            Console.WriteLine(Pinned(new[] { 1, 2, 3 }, "ab", 5) + " " + Pinned(new[] { 4, 5 }, "xyz", 0));
            Console.WriteLine(Search(new[] { 4, 5 }, 5, "a") + " " + Search(new[] { 4, 5 }, 6, "b"));
            Console.WriteLine(new Square<int>().Text + " " + new Square<string>().Text);
            Console.WriteLine(Initialized(new Box { Value = 11 }));
            markers[Position.BottomRight] = new Marker { Corner = new Point { X = 2, Y = 9 } };
            Console.WriteLine(Chained(null));
            markers[Position.TopLeft] = new Marker { Offset = new Point { X = 4 } };
            Console.WriteLine(Chained(new[] { 1 }));
            Console.WriteLine(Lifted(null, new Border()));
            Console.WriteLine(Lifted(new Line { Width = 3, Name = "ab" }, new Border { Bottom = new Line { Width = 5, Start = new Point { X = 6 } } }));
            Console.WriteLine(FieldBacked());
            Console.WriteLine(Viewed(null, null) + " " + Viewed(new Dictionary<string, int> { ["a"] = 2, ["b"] = 3 }, new[] { 1, 2 }));
            Console.WriteLine(Counted(null, null) + " " + Counted(new[] { 1, 2 }, new List<string> { "abc" }));
            return 0;
        }

        private static void Count(object sender, EventArgs e)
        {
            Console.WriteLine("changed");
        }

        private static void Report(object sender, ErrorEventArgs e)
        {
            Console.WriteLine("failed: " + e.Message);
        }
    }
}
