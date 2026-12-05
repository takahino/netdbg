// 逆コンパイルの段階 3 の残り (TODO 268) の見本: 捕まえた変数を持つラムダ、文が 2 つ以上のラムダ、文字列の switch、
// 文字列の補間、呼び出す相手を先に読む形、フィールドの初期化子。出力が変わらないことと、戻した C# の形を見る。
using System;
using System.Collections.Generic;
using System.Linq;

class Counter
{
    private int count = 3;
    private string label = "counter";
    private readonly List<string> items = new List<string>();
    public static int Created = 10;

    public int Count => count;

    public void Add(string item)
    {
        items.Add(item);
        count++;
    }

    public string Describe() => $"{label}: {count} ({string.Join(",", items)})";
}

/// WinForms のデザイナーと同じ形 (捕まえた変数に、初期化子つきの new を入れる。配列を AddRange する)。
class Box
{
    public string Name { get; set; }
    public int Left { get; set; }
    public List<object> Items { get; } = new List<object>();
}

class Program
{
    static string Receivers()
    {
        var form = new Box { Name = "main", Left = 3 };
        var other = new Box { Name = "other" };
        form.Items.AddRange(new object[] { "Red", "Green" });
        Action show = () => other.Name = form.Name + "!";
        show();
        other.Items.AddRange(new object[] { form, other });
        return other.Name + form.Items.Count + other.Items.Count + form.Left;
    }

    static int Captured(int limit)
    {
        int seen = 0;
        var values = new List<int> { 5, 1, 8, 3, 9 };
        values.ForEach(v => { if (v > limit) seen++; });
        return seen;
    }

    static string MultiStatement(IEnumerable<int> values)
    {
        var parts = values.Select(v =>
        {
            int doubled = v * 2;
            string text = doubled.ToString();
            return text + "!";
        });
        return string.Join(" ", parts);
    }

    static int Classify(string name)
    {
        switch (name)
        {
            case "alpha": return 1;
            case "beta": return 2;
            case "gamma": return 3;
            case "delta": return 4;
            case "epsilon": return 5;
            case "zeta": return 6;
            case "eta": return 7;
            default: return 0;
        }
    }

    static string Interpolated(string name, int count, double ratio)
    {
        return $"{name} has {count} items ({ratio:F2}), next {count + 1}";
    }

    static int CallTarget()
    {
        var counter = new Counter();
        counter.Add("a");
        counter.Add("b");
        var list = new List<int>();
        list.AddRange(new[] { 1, 2, 3 });
        return counter.Count + list.Count;
    }

    static Func<int, int> MakeAdder(int amount)
    {
        return x => x + amount;
    }

    // 2 つのスコープの変数を捕まえる（入れ子の表示用のクラス。内側が CS$<>8__locals1 で外側を指す）。
    static string NestedScopes(int start, int count)
    {
        int total = start;
        var results = new List<string>();
        for (int i = 0; i < count; i++)
        {
            int step = i + 1;
            Func<int> add = () => total += step;
            results.Add(add().ToString() + "/" + step);
        }
        return string.Join(",", results) + " " + total;
    }


    // 外の引数と同じ名前の引数を持つ、何も捕まえないラムダ（C# 8 からの名前の隠し）。
    static int Shadowed(int value, int factor)
    {
        return Apply(value, (value, factor) => value * factor + 1) + factor;
    }

    static int Apply(int value, Func<int, int, int> f)
    {
        return f(value, 2);
    }

    // 本体に goto が残るラムダ（`&&` と `??` の入った条件の値）。外のメソッドにもラベルがあり、名前が重ならないこと。
    static string Jumping(int? size, string kind, int[] values)
    {
        var results = new List<int>();
        Action add = () =>
        {
            int value = (!size.HasValue && kind == "s") ? 4000 : size ?? 0;
            results.Add(value);
        };
        add();
        int total = (!size.HasValue && kind == "t") ? -1 : size ?? values.Length;
        return string.Join(",", results) + " " + total;
    }

    // ラムダの中のラムダが、外のメソッドの同じスコープの変数を捕まえる（どちらも同じ表示用のクラスのメソッド）。
    static string NestedLambda(List<int> values, string prefix, int limit)
    {
        var parts = values.Select(v => values.Where(w => w > limit).Count() + prefix + v);
        return string.Join(",", parts);
    }

    // 3 つのスコープの変数を捕まえる（表示用のクラスが 3 段。いちばん内側のラムダは、外側を 2 段たどって読む）。
    static string ThreeScopes(int start, int count)
    {
        int total = start;
        var results = new List<string>();
        for (int i = 0; i < count; i++)
        {
            int step = i + 1;
            if (step > 1)
            {
                int scale = step * 10;
                Func<int> add = () => total += step * scale;
                results.Add(add().ToString());
            }
        }
        return string.Join(",", results) + " " + total;
    }

    // ラムダの中で作るラムダが、外のラムダの引数を捕まえる（ラムダの本体が、自分の表示用のクラスを作る）。
    static string LambdaParameterCaptured(List<int> values, List<int> others, string prefix)
    {
        var pairs = values.SelectMany(v => others.Select(o => prefix + (v + o)));
        return string.Join(",", pairs);
    }

    static void Main()
    {
        Console.WriteLine(ThreeScopes(2, 4));
        Console.WriteLine(LambdaParameterCaptured(new List<int> { 1, 2 }, new List<int> { 10, 20 }, "q"));
        Console.WriteLine(Captured(4));
        Console.WriteLine(MultiStatement(new[] { 1, 2, 3 }));
        foreach (var name in new[] { "alpha", "gamma", "eta", "omega" })
        {
            Console.WriteLine(Classify(name));
            Console.WriteLine(NestedScopes(name.Length, 3));
        }
        Console.WriteLine(Interpolated("box", 3, 0.5));
        Console.WriteLine(CallTarget());
        Console.WriteLine(MakeAdder(10)(5));
        var counter = new Counter();
        counter.Add("x");
        Console.WriteLine(counter.Describe());
        Console.WriteLine(Counter.Created);
        Console.WriteLine(Receivers());
        Console.WriteLine(Shadowed(4, 3));
        Console.WriteLine(NestedLambda(new List<int> { 1, 5, 9 }, "p", 4));
        Console.WriteLine(Jumping(null, "s", new[] { 1 }) + " " + Jumping(null, "t", new[] { 1, 2 }) + " " + Jumping(7, "s", new int[0]));
    }
}
