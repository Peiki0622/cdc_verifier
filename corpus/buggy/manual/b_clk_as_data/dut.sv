module b_clk_as_data (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    output logic q_b
);
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) q_b <= 1'b0;
        else        q_b <= clk_a;
    end
endmodule
