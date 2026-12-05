// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: 式木のラムダ（`Expression<Func<…>>`）を C# のラムダに戻す
// （D-125）。C# のコンパイラは、式木を受ける所に渡したラムダを `Expression.Lambda(…)` の組み立てにする。戻した C# を
// コンパイルし直して動かし、出力（`Compile()` した結果と、式木の `ToString()`）がこのプログラムと同じになることを確かめる。
using System;
using System.Collections.Generic;
using System.Linq;
using System.Linq.Expressions;

namespace Samples
{
    public enum Kind
    {
        None,
        Small,
        Large,
    }

    public class Item
    {
        public int Id { get; set; }
        public string Name { get; set; }
        public Kind Kind { get; set; }
        public int? Rank { get; set; }
        public List<int> Tags { get; set; } = new List<int>();
        public int Count;
        public string Describe(int times) => Name + times;
        public static int Twice(int x) => x * 2;
    }

    public class Summary
    {
        public string Title { get; set; }
        public int Size { get; set; }
    }

    public static class Program
    {
        private static int seed = 7;
        private static readonly Item Sample = new Item { Id = 3, Name = "abc", Kind = Kind.Large, Rank = 5, Tags = { 1, 4, 9 }, Count = 2 };

        // 受け取った式木を、文字列と実行の結果にして出す。
        private static string Show<T>(Expression<Func<Item, T>> e) => e.ToString() + " => " + e.Compile()(Sample);

        private static string ShowFlag(Expression<Func<Item, bool>> e) => e.ToString() + " => " + e.Compile()(Sample);

        private static string ShowPair(Expression<Func<Item, int, int>> e) => e.ToString() + " => " + e.Compile()(Sample, 10);

        private static string ShowValue(Expression<Func<int>> e) => e.ToString() + " => " + e.Compile()();

        // 捕まえた変数は、式木の文字列に表示用のクラスの名前（番号つき）が出るので、実行の結果だけを出す。
        private static string Run(Expression<Func<Item, bool>> e) => e.Compile()(Sample).ToString();

        private static string RunValue<T>(Expression<Func<Item, T>> e) => e.Compile()(Sample).ToString();

        // 引数のプロパティとフィールド、比較と論理、定数。
        public static string Members()
        {
            return ShowFlag(i => i.Id == 3) + "\n"
                + ShowFlag(i => i.Id > 1 && i.Name != null || i.Count < 0) + "\n"
                + ShowFlag(i => !(i.Count >= 2)) + "\n"
                + Show(i => i.Count + i.Id * 2 - 1) + "\n"
                + Show(i => i.Name.Length);
        }

        // 捕まえた変数（ローカル変数、引数、static フィールド）。
        public static string Captured(int limit)
        {
            string prefix = "ab";
            return Run(i => i.Id < limit) + "\n"
                + Run(i => i.Name.StartsWith(prefix)) + "\n"
                + Show(i => i.Id + seed) + "\n"
                + RunValue(i => i.Tags.Where(t => t < limit).Count());
        }

        // 列挙型と Nullable の比較（変換が入る）。
        public static string Converted()
        {
            return ShowFlag(i => i.Kind == Kind.Large) + "\n"
                + ShowFlag(i => i.Rank > 3) + "\n"
                + ShowFlag(i => i.Rank == null) + "\n"
                + Show(i => (long)i.Id) + "\n"
                + Show(i => (object)i.Count);
        }

        // 呼び出し（インスタンス、静的、拡張メソッド）、new、初期化子、条件、??。
        public static string Calls()
        {
            return Show(i => i.Describe(2)) + "\n"
                + Show(i => Item.Twice(i.Id)) + "\n"
                + Show(i => i.Tags.Contains(4)) + "\n"
                + Show(i => Enumerable.Sum(i.Tags)) + "\n"
                + Show(i => new Summary { Title = i.Name, Size = i.Tags.Count }.Title) + "\n"
                + Show(i => new List<int> { i.Id, i.Count }.Count) + "\n"
                + Show(i => i.Id > 2 ? "big" : "small") + "\n"
                + Show(i => i.Rank ?? -1) + "\n"
                + ShowPair((i, n) => i.Id * n);
        }

        // ほかのアセンブリの型の引数の無いコンストラクター（このモジュールにコンストラクターのトークンが無い）、decimal の定数、
        // Nullable の null を 2 回使うもの（Debug は既定値の変数に `default` を入れ直す）。
        public static string Constants()
        {
            return Show(i => new System.Text.StringBuilder().Capacity > 0) + "\n"
                + ShowFlag(i => (decimal)i.Id * 1.5m > 2m) + "\n"
                + ShowFlag(i => i.Rank != null && (i.Rank == null || i.Id > 0));
        }

        // 入れ子のラムダ（Enumerable の引数はデリゲート、外の引数を使う）。
        public static string Nested()
        {
            return Show(i => i.Tags.Where(t => t > i.Count).Count()) + "\n"
                + Show(i => i.Tags.Any(t => t == i.Id + 1)) + "\n"
                + ShowValue(() => seed * 3);
        }

        // 配列の作成と `typeof`。
        public static string Arrays(int size)
        {
            Expression<Func<Item, int[]>> all = i => new[] { i.Id, i.Id + 1 };
            Expression<Func<object, bool>> typed = o => o != null && o.GetType() == typeof(string);
            Expression<Func<int, string[]>> sized = n => new string[n];
            string condition = "0";
            if (new[] { 3, 4 }.AsQueryable().Where(v => v == size).Count() >= 1)
            {
                condition = "1";
            }
            return condition + all + " " + all.Compile()(new Item { Id = 4 })[1] + " " + typed + " " + typed.Compile()("x") + " " + sized + sized.Compile()(3).Length;
        }

        public static int Main()
        {
            Console.WriteLine(Arrays(4));
            Console.WriteLine(Members());
            Console.WriteLine(Captured(5));
            Console.WriteLine(Converted());
            Console.WriteLine(Calls());
            Console.WriteLine(Nested());
            Console.WriteLine(Constants());
            return 0;
        }
    }
}
