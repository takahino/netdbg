// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: 段階 2 の式と制御構造。
// 逆コンパイルした C# をコンパイルし直して動かし、出力がこのプログラムと同じになることを確かめる。
using System;
using System.Collections.Generic;
using System.Text;

namespace Samples
{
    // 上の位が立った旗。`(a & High) != 0` は IL で `cgt.un` になり、符号つきの `> 0` に戻すと偽になる。
    [Flags]
    public enum Access
    {
        None = 0,
        Read = 1,
        High = unchecked((int)0x80000000),
    }

    public enum Color : byte
    {
        Red = 1,
        Green = 2,
        Blue = 4,
    }

    public struct Point
    {
        public int X;
        public int Y;

        public Point(int x, int y)
        {
            X = x;
            Y = y;
        }

        public int Manhattan()
        {
            return Math.Abs(X) + Math.Abs(Y);
        }
    }

    public class Counter
    {
        private int count;

        public int Count
        {
            get { return count; }
            set { count = value; }
        }

        public void Add(int amount)
        {
            count += amount;
        }
    }

    // ローカル関数（D-123）: 捕まえないもの（static、static を書かないもの、this を使うもの）、再帰、ローカル関数から呼ぶもの、
    // デリゲートにするもの。捕まえるもの（Offset）は、型のメソッドのまま。
    public sealed class Calculator
    {
        private readonly int scale = 3;

        public int Compute(int n)
        {
            int Twice(int x) => x * 2;
            int Fact(int x) => x <= 1 ? 1 : x * Fact(x - 1);
            static int Square(int x) => x * x;
            int Scale(int x) => x * scale;
            int Both(int x) => Twice(x) + Square(x);
            Func<int, int> square = Square;
            return Twice(n) + Fact(n) + square(n) + Scale(n) + Both(n);
        }

        public int Shifted(int n)
        {
            int Offset(int x) => x + n;
            return Offset(1) + Offset(2);
        }

        // 外のメソッドのローカル変数（型から `text` と名付く）に隠されるフィールド。ローカル関数とラムダの中では `this.text`
        // と書く（省くと外のローカル変数を読む）。
        private readonly string text = "field";

        public string Labeled(int n)
        {
            string local = n.ToString();
            string Get() => text + "!";
            Func<string> f = () => text + "?";
            return local + Get() + f();
        }

        // 捕まえるローカル関数（D-123 の 2 版）: 構造体の表示用のクラスを ref で受ける。書き換える変数と、外の this。
        public int Totals(int n)
        {
            int total = 0;
            void Add(int x)
            {
                total += x * scale;
            }
            for (int i = 0; i < n; i++)
            {
                Add(i);
            }
            return total;
        }

        // ループの中で捕まえるもの（回るたびに別の変数）と、捕まえるローカル関数から別のローカル関数を呼ぶもの。
        public int Scoped(int n)
        {
            int sum = 0;
            for (int i = 0; i < n; i++)
            {
                int k = i + 1;
                int Mul(int x) => x * k;
                int Twice(int x) => Mul(x) * 2;
                sum += Twice(n);
            }
            return sum;
        }

        // デリゲートにするもの（クラスの表示用のクラスのメソッドになる）と、ラムダから呼ぶもの。
        public int Bumped(int n)
        {
            int count = 0;
            void Bump() => count += n;
            int Times(int x) => x * count;
            Action bump = Bump;
            bump();
            bump();
            Func<int, int> twice = x => Times(x) + 1;
            return twice(2);
        }

        // デリゲートにするローカル関数を、ループの中で作る（回るたびに別の変数）。持ち越したデリゲートは、その周の値を読む。
        public int Looped(int n)
        {
            var saved = new List<Func<int>>();
            for (int i = 0; i < n; i++)
            {
                int k = i * 10;
                int Read() => k;
                saved.Add(Read);
            }
            int sum = 0;
            foreach (Func<int> f in saved)
            {
                sum += f();
            }
            return sum;
        }

        // switch の節の中のローカル関数と、外の引数と同じ名前の引数（C# 8 の名前の隠し）。
        public int Sectioned(int n, int x)
        {
            switch (n)
            {
                case 1:
                    int bonus = x + 1;
                    int Add(int x) => x + bonus;
                    Func<int, int> add = Add;
                    return add(100);
                default:
                    return 0;
            }
        }

        // 入れ子のスコープ（外側と内側の表示用のクラス）と、ジェネリックなメソッド（まだ戻さない）。
        public int Scopes(int n)
        {
            int outer = n;
            int total = 0;
            for (int i = 0; i < 2; i++)
            {
                int inner = i;
                void Accumulate() => total += outer + inner;
                Action run = Accumulate;
                run();
            }
            return total;
        }

        // 構造体の形の続き: 2 つのスコープ（ref が 2 つ）、外のメソッドが触らない変数、フィールドと同じ名前の引数を捕まえる
        // もの、外の引数と同じ名前の引数、呼び出しをまたいで読む捕まえた変数、switch の節の中。
        private int name = 1;

        public sealed class Holder
        {
            public int Value;
        }

        private static int Pair(int a, Holder b) => a * 100 + b.Value;

        public int TwoScopes(int n)
        {
            int outer = n;
            int sum = 0;
            for (int i = 0; i < 2; i++)
            {
                int inner = i;
                void Acc(int x)
                {
                    sum += x + outer + inner;
                }
                Acc(1);
            }
            return sum;
        }

        public bool Visited()
        {
            bool visited;
            void Visit()
            {
                visited = true;
            }
            bool Seen() => visited;
            Visit();
            return Seen();
        }

        public int Named(int name)
        {
            void Set()
            {
                this.name = name;
            }
            Set();
            return this.name;
        }

        public int SameParameter(int x)
        {
            int total = x;
            int AddTo(int x) => total + x;
            return AddTo(5);
        }

        public int Ordered(int n)
        {
            int total = n;
            int Bump()
            {
                total += 10;
                return total;
            }
            return Pair(total, new Holder { Value = Bump() });
        }

        public int Switched(int n)
        {
            switch (n)
            {
                case 1:
                    int bonus = n * 3;
                    int Plus(int x) => x + bonus;
                    return Plus(1);
                case 2:
                    return 2;
                default:
                    return -1;
            }
        }

        // 名前の重なる外のメソッド（オーバーロード）のローカル関数。どの版にも同じ名前のもの（Flag）がある。捕まえないもの、
        // 構造体の表示用のクラスを ref で受けるもの、デリゲートにするもの（クラスの表示用のクラスのメソッド）。
        public int Over(int n)
        {
            static int Flag(int x) => x + 1;
            return Flag(n);
        }

        public int Over(string s)
        {
            int extra = s.Length;
            int Flag(int x) => x * 2;
            int Extra(int x) => x + extra;
            return Flag(s.Length) + Extra(1);
        }

        public int Over(int a, int b)
        {
            int sum = a;
            int Flag() => sum += b;
            Func<int> grow = Flag;
            return Flag() + grow();
        }

        public T Pick<T>(T value)
        {
            T kept = value;
            T Get() => kept;
            Func<T> get = Get;
            return get();
        }
    }

    public static class Program
    {
        private static readonly string[] Words = { "alpha", "beta", "gamma" };

        private static int Classify(int value)
        {
            if (value < 0)
            {
                return -1;
            }
            else if (value == 0)
            {
                return 0;
            }
            return 1;
        }

        private static int SumTo(int limit)
        {
            int total = 0;
            for (int i = 1; i <= limit; i++)
            {
                if (i % 3 == 0)
                {
                    continue;
                }
                if (total > 1000)
                {
                    break;
                }
                total += i;
            }
            return total;
        }

        private static int CountDown(int start)
        {
            int steps = 0;
            do
            {
                start -= 2;
                steps++;
            }
            while (start > 0);
            return steps;
        }

        private static string Name(int day)
        {
            switch (day)
            {
                case 0:
                    return "sun";
                case 1:
                    return "mon";
                case 2:
                case 3:
                    return "mid";
                default:
                    return "other";
            }
        }

        private static int Divide(int a, int b)
        {
            try
            {
                return a / b;
            }
            catch (DivideByZeroException)
            {
                return -1;
            }
            finally
            {
                Console.WriteLine("divided " + a);
            }
        }

        private static long Nested(int n)
        {
            long product = 1;
            for (int i = 1; i <= n; i++)
            {
                int j = 0;
                while (j < i)
                {
                    product += i * j;
                    j++;
                }
            }
            return product;
        }

        private static bool IsHigh(Access access)
        {
            return (access & Access.High) != 0;
        }

        private static bool Flags(int value, Color color)
        {
            bool even = value % 2 == 0;
            bool blue = (color & Color.Blue) != 0;
            return even != blue;
        }

        private static double Average(int[] values)
        {
            if (values.Length == 0)
            {
                return 0.0;
            }
            double sum = 0;
            for (int i = 0; i < values.Length; i++)
            {
                sum += values[i];
            }
            return sum / values.Length;
        }

        private static string Join(List<string> parts, char separator)
        {
            StringBuilder builder = new StringBuilder();
            for (int i = 0; i < parts.Count; i++)
            {
                if (i > 0)
                {
                    builder.Append(separator);
                }
                builder.Append(parts[i]);
            }
            return builder.ToString();
        }

        private static int Twice(int x)
        {
            return x * 2;
        }

        private static uint Unsigned(uint a, uint b)
        {
            return a / b + (a % b);
        }

        // continue が 2 つ以上あるループ（1 つ目は if で包めるが、2 つ目は入れ子の中に残る）。
        private static int Skipping(List<string> items)
        {
            int count = 0;
            foreach (string item in items)
            {
                if (item.Length == 0)
                {
                    continue;
                }
                if (item == "skip")
                {
                    continue;
                }
                count += item.Length;
                // ループの最後の foreach（インターフェイスの列挙子）。抜ける leave が、外のループの条件へ直に飛ぶ。
                foreach (string other in (IEnumerable<string>)items)
                {
                    count += other.Length;
                }
            }
            int i = 0;
            while (i < items.Count)
            {
                string item = items[i++];
                if (item.Length == 0) continue;
                if (item[0] == 's') continue;
                count++;
            }
            return count;
        }

        // Deconstruct を持つ型の分解の foreach（record struct）と、値型のオブジェクト初期化子。
        private readonly struct Area
        {
            public Area(string sheet, string size)
            {
                Sheet = sheet;
                Size = size;
            }

            public string Sheet { get; }

            public string Size { get; }

            public void Deconstruct(out string sheet, out string size)
            {
                sheet = Sheet;
                size = Size;
            }
        }

        private struct Key
        {
            public int Kind { get; set; }
            public string Name;
        }

        private static string Areas(List<Area> areas)
        {
            string text = "";
            foreach (var (sheet, size) in areas)
            {
                text += sheet + size;
            }
            Key key = new Key { Kind = 3, Name = "k" };
            return text + key.Kind + key.Name;
        }

        // タプルの分解の foreach（値型の列挙子とインターフェイスの列挙子。捨てる `_` も）。
        private static string Pairs(List<(int Id, string Name)> pairs, IEnumerable<(string Key, int Value)> others)
        {
            string text = "";
            foreach (var (id, name) in pairs)
            {
                text += id + name;
            }
            foreach (var (_, name) in pairs)
            {
                text += name.Length;
            }
            foreach (var (key, value) in others)
            {
                text += key + value;
            }
            return text;
        }

        // 文字列の foreach（`for (i = 0; i < s.Length; i++) { c = s[i]; … }` と、Debug の写し `t = s;`）。
        private static int Vowels(string text)
        {
            int count = 0;
            foreach (char c in text)
            {
                if ("aeiou".IndexOf(c) >= 0)
                {
                    count++;
                }
            }
            return count;
        }

        // 範囲で分ける switch 式と switch 文（関係パターン。`<= 90`、`>= '0' and <= '9'`）。
        private static int Rotation(uint value) => value switch
        {
            <= 90 => (int)value,
            <= 180 => 90 - (int)value,
            255 => 255,
            _ => -1,
        };

        private static int HexDigit(char c)
        {
            switch (c)
            {
                case >= '0' and <= '9':
                    return c - '0';
                case >= 'a' and <= 'f':
                    return c - 'a' + 10;
                default:
                    return -1;
            }
        }

        // 等しいかだけで分ける switch 式（Debug は前とうしろに `if (1 == 0) { }` を置き、各節が値を入れて合流へ飛ぶ）。
        private static double Dpi(int density, byte units) => units switch
        {
            1 => density,
            2 => density * 2.54,
            _ => 0.0,
        };

        private static string Kind(int code)
        {
            string text = code switch
            {
                4 => "four",
                6 => "six",
                9 => "nine",
                _ => "other",
            };
            return text + "!";
        }

        public static int Main()
        {
            Console.WriteLine(Classify(-5) + " " + Classify(0) + " " + Classify(7));
            Console.WriteLine(SumTo(20));
            Console.WriteLine(Skipping(new List<string> { "a", "", "skip", "bc", "sx" }));
            Console.WriteLine(CountDown(9));
            Console.WriteLine(Name(0) + Name(2) + Name(9));
            Console.WriteLine(Divide(10, 2) + " " + Divide(1, 0));
            Console.WriteLine(Nested(5));
            Console.WriteLine(Flags(4, Color.Blue) + " " + Flags(3, Color.Red));
            Console.WriteLine(IsHigh(Access.High | Access.Read) + " " + IsHigh(Access.Read));
            Console.WriteLine(Average(new[] { 1, 2, 3, 4 }));
            Console.WriteLine(Join(new List<string>(Words), '-'));
            Point point = new Point(3, -4);
            Console.WriteLine(point.Manhattan());
            Counter counter = new Counter();
            counter.Count = 5;
            counter.Add(3);
            Console.WriteLine(counter.Count);
            Func<int, int> twice = Twice;
            Console.WriteLine(twice(21));
            Console.WriteLine(Unsigned(4000000000u, 7u));
            char letter = 'x';
            Console.WriteLine(letter == 'x' ? "x" : "?");
            Console.WriteLine(Vowels("education") + " " + Vowels(""));
            Console.WriteLine(new Calculator().Compute(4) + " " + new Calculator().Shifted(5));
            Console.WriteLine(new Calculator().Totals(4) + " " + new Calculator().Scoped(3) + " " + new Calculator().Bumped(2) + " " + new Calculator().Labeled(7));
            Console.WriteLine(new Calculator().Looped(3) + " " + new Calculator().Sectioned(1, 5) + " " + new Calculator().Scopes(3) + " " + new Calculator().Pick("p"));
            Console.WriteLine(new Calculator().TwoScopes(3) + " " + new Calculator().Visited() + " " + new Calculator().Named(9) + " " + new Calculator().SameParameter(2) + " " + new Calculator().Ordered(4) + " " + new Calculator().Switched(1) + " " + new Calculator().Switched(5));
            Console.WriteLine(new Calculator().Over(4) + " " + new Calculator().Over("abc") + " " + new Calculator().Over(1, 2));
            Console.WriteLine(Areas(new List<Area> { new Area("a", "1"), new Area("b", "2") }));
            Console.WriteLine(Pairs(new List<(int Id, string Name)> { (1, "a"), (2, "bc") }, new[] { ("x", 5), ("y", 6) }));
            Console.WriteLine(Rotation(5) + " " + Rotation(100) + " " + Rotation(255) + " " + Rotation(300) + " " + HexDigit('7') + HexDigit('c') + HexDigit('z'));
            Console.WriteLine(Dpi(3, 1) + " " + Dpi(3, 2) + " " + Dpi(3, 7) + " " + Kind(4) + Kind(6) + Kind(9) + Kind(1));
            return 0;
        }
    }
}
