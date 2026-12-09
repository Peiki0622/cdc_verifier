module b_clk_gate_and_data (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic en_in,
    input  logic d_b,
    output logic q_b
);
    logic en_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) en_a <= 1'b0;
        else        en_a <= en_in;
    end

    wire gclk = clk_b & en_a;
    always_ff @(posedge gclk or negedge rst_n) begin
        if (!rst_n) q_b <= 1'b0;
        else        q_b <= d_b;
    end
endmodule
