// トップレベル文（C# 9）。コンパイラは Program.<Main>$ を作る（await があれば async の <Main>$ と、入口の <Main>）。
// 戻した C# も、メソッドで包まずにトップレベル文に戻す（D-126）。
using System;
using System.Linq;
using System.Threading.Tasks;

int total = 0;
foreach (int value in new[] { 1, 2, 3 })
{
    total += Twice(value);
}
Console.WriteLine("total " + total);
Func<int, int> shifted = x => x + total;
Console.WriteLine("shifted " + shifted(10));
Bump();
Console.WriteLine("bumped " + total);
Console.WriteLine(string.Join(",", args.Select(a => a.Length)));
await Task.Delay(1);
Console.WriteLine(Greeter.Hello("top"));
Console.WriteLine(Program.Version + " " + Program.Count());
return total > 0 ? 0 : 1;

static int Twice(int x) => x * 2;

void Bump()
{
    total++;
}

public partial class Program
{
    public const string Version = "1.0";

    public static int Count() => 3;
}

static class Greeter
{
    public static string Hello(string name) => "hello " + name;
}
