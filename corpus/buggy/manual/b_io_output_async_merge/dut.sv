module b_io_output_async_merge (
    input  logic clk_a,
    input  logic clk_b,
    input  logic da,
    input  logic db,
    output logic irq_out
);
    logic fa, fb;
    always_ff @(posedge clk_a) fa <= da;
    always_ff @(posedge clk_b) fb <= db;
    assign irq_out = fa | fb;
endmodule
