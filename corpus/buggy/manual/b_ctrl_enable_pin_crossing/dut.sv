module b_ctrl_enable_pin_crossing (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en_in,
    input  logic [7:0] d_b,
    output logic [7:0] q_b
);
    logic en_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) en_a <= 1'b0;
        else        en_a <= en_in;
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n)     q_b <= 8'd0;
        else if (en_a)  q_b <= d_b;
    end
endmodule
